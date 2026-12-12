// SPDX-License-Identifier: AGPL-3.0-or-later
//! Production common-family and body-realization fitting. A camera-local fit
//! never becomes a family target, and experimental evidence cannot enter a cohort.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use looklab_body::{Cct, InputTransform, TransformVersion};
use looklab_export::card::{CardMeta, CardOptions, card_status, write_card};
use looklab_export::checked_appearance;
use looklab_fit::gauge::{ComponentGauge, WbModeClass};
use looklab_fit::hierarchical::{
    BodyData, BodyParameters, BodyPin, BodyResume, BodyWarmStart, CheckpointProgress, FamilyData,
    FamilyFirmwareId, FamilyMode, FamilyParameters, FirmwareId, GaugeScope, HierImage, HierInput,
    HierOptions, HierState, NativeAttempt, NativeEndpoint, NativeEndpointFamilyClip,
    NativeEndpointResidualMask, RealizationData, RealizationWarmStart, ReservedRealization,
    certify_native_endpoint, fit_family_update, fit_hierarchical, fit_realizations,
    native_stage_digest,
};
use looklab_fit::{
    ContributorId, ExposureGauge, ExposureModeId, FitOptions, ImageIntent, ImageNuisances,
    ImageProjection, PreviousSupport, ProbeUncertainty, StageLambdas, firmware_images, post_clip,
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
    JobLease, NewRealizationRevision, RealizationEstimator, RealizationSelection, RealizationStage,
    SelectionOutcome, SelectionRef,
};
use looklab_server::root_context;
use looklab_server::{BlobError, BlobHash, BlobStore, ContributionId, CredentialId, FsBlobStore};
use looklab_trust::{
    BoundRootComparisons, DriftGateReport, EffectiveContributorId, GateInput, GateKind, GateReport,
    GatedUnion, ProbeEstimate as TrustProbeEstimate, ProbeSupport as TrustProbeSupport, Reputation,
    ReputationUpdate, RootGateReport, RootObservation, Standing, Tier, TrustParams, VersionId,
    VersionProbes, gate_reanchor, gate_reanchor_bound, gate_release, gate_release_bound,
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
use crate::jobs::{FamilyJob, JobId, JobKind, JobOwnership, JobPayload};
use crate::model_assessment::diagnostics::{
    CameraLocalDiagnostics, DIAGNOSTIC_FIT_FORMAT, DIAGNOSTIC_FORMAT, DiagnosticBudget,
    DiagnosticProbe, DiagnosticSource,
};
use crate::pool::{EvidenceRole, EvidenceScope, LookPool, PoolImage};
use crate::refit::{
    GaugeConvention, GaugeDesignationUse, GaugeReanchor, HeldOutRefit, LOOK_ARTIFACT, RefitOutcome,
    ReleaseRecord, ReleaseTarget, StoredProbe,
};
use crate::root_comparison::{Decision as BoundRootDecision, FamilyOperand, SavedFamilyOperand};
use crate::roots::{self, RootData};
use crate::source_identity;
use crate::weights::{self, ConsistencyScores, WeightedFamily};

mod scoped_work;
pub(crate) use scoped_work::{calibrate, fit_family_job, fit_realization_job};

#[cfg(feature = "fit-replay")]
mod conditional_replay;
#[cfg(feature = "fit-replay")]
pub use conditional_replay::{ConditionalReplayReport, replay_conditional_members};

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
    state: StoredFitState<'a>,
}

#[derive(Serialize)]
struct StoredFitState<'a> {
    firmware: &'a [(FamilyFirmwareId, [f64; 2])],
    #[serde(skip_serializing_if = "Option::is_none")]
    firmware_reference: Option<&'a FirmwareId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_firmware: Option<&'a looklab_fit::LocalFirmwareReport>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    profiled_log_sigma: &'a ContributorNoise,
    #[serde(skip_serializing_if = "<[ImageId]>::is_empty")]
    fit_rows: &'a [ImageId],
    #[serde(skip_serializing_if = "<[f64]>::is_empty")]
    response_coefficients: &'a [f64],
    pooled_cap: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    recipe_local_modes: Option<&'a RecipeLocalModes>,
    #[serde(skip_serializing_if = "<[looklab_fit::RealizationCaptureNuisance]>::is_empty")]
    capture_nuisances: &'a [looklab_fit::RealizationCaptureNuisance],
    #[serde(skip_serializing_if = "Option::is_none")]
    native_not_fitted: Option<looklab_schema::NotFittedReason>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct RecipeLocalModes {
    pub(crate) exposure: Vec<ExposureModeOffset>,
    pub(crate) wb: Vec<WbModeOffset>,
}

#[derive(Deserialize)]
struct PinnedFirmware {
    state: PinnedFirmwareState,
}

#[derive(Deserialize)]
struct PinnedFirmwareState {
    firmware: Vec<(StoredFirmwareId, [f64; 2])>,
    #[serde(default)]
    firmware_reference: Option<FirmwareId>,
    #[serde(default)]
    local_firmware: Option<looklab_fit::LocalFirmwareReport>,
}

#[derive(Deserialize)]
struct StoredFirmwareId {
    family: LookId,
    #[serde(default)]
    realization: Option<BodyRealizationId>,
    firmware: FirmwareId,
}

type ContributorNoise = BTreeMap<EffectiveContributorId, f64>;

#[derive(Serialize, Deserialize)]
struct PinnedFitInputs {
    log_sigma: ContributorNoise,
    aliases: BTreeMap<looklab_trust::CredentialId, EffectiveContributorId>,
    lambdas: StageLambdas,
    firmware: Vec<(FamilyFirmwareId, [f64; 2])>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    firmware_references: Vec<(BodyRealizationId, FirmwareId)>,
    /// The family fit's typed arms, so pinned stages publish the same typed table.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    firmware_arms: Vec<(FamilyFirmwareId, looklab_fit::hierarchical::FirmwareArm)>,
}

#[derive(Deserialize)]
struct LegacyPinnedFitInputs {
    log_sigma: ContributorNoise,
    aliases: BTreeMap<looklab_trust::CredentialId, EffectiveContributorId>,
    lambdas: StageLambdas,
    firmware: Vec<(StoredFirmwareId, [f64; 2])>,
}

impl PinnedFitInputs {
    fn firmware_reference_matches(
        &self,
        realization: &BodyRealizationId,
        reference: Option<&FirmwareId>,
    ) -> bool {
        self.firmware_references
            .iter()
            .find(|(id, _)| id == realization)
            .map_or_else(
                || {
                    !self
                        .firmware
                        .iter()
                        .any(|(id, _)| &id.realization == realization)
                },
                |(_, pinned)| Some(pinned) == reference,
            )
    }

    fn apply(
        &self,
        options: &mut HierOptions,
        target: &FamilyTargetId,
        pool: &LookPool,
        bodies: &mut [BodyData],
        control: &BTreeMap<BodyRealizationId, ControlEvidence>,
        contributor_count: usize,
    ) -> Result<()> {
        options.pinned_lambdas.insert(target.clone(), self.lambdas);
        options.firmware.clone_from(&self.firmware);
        let pinned_rows: BTreeMap<_, _> = pool
            .images
            .iter()
            .filter_map(|image| {
                let credential = EffectiveContributorId::from(image.credential.trust);
                let contributor = self
                    .aliases
                    .get(&image.credential.trust)
                    .copied()
                    .or_else(|| {
                        self.log_sigma
                            .contains_key(&credential)
                            .then_some(credential)
                    })
                    .unwrap_or(image.contributor);
                self.log_sigma
                    .get(&contributor)
                    .map(|sigma| (image.image.id, (contributor, *sigma)))
            })
            .collect();
        let mut offsets = BTreeMap::new();
        for realization in bodies.iter_mut().flat_map(|body| &mut body.realizations) {
            for (tag, row) in realization
                .images
                .iter_mut()
                .zip(&control[&realization.id].fit_rows)
            {
                let Some((contributor, sigma)) = pinned_rows.get(row) else {
                    continue;
                };
                let next = u32::try_from(contributor_count + offsets.len()).map_err(|_| {
                    WorkerError::Data("too many contributor noise groups".to_owned())
                })?;
                let id = *offsets.entry(*contributor).or_insert(ContributorId(next));
                tag.image.contributor = id;
                options.pinned_sigma.insert(id, *sigma);
            }
        }
        Ok(())
    }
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
    #[serde(skip)]
    fit_rows: Vec<ImageId>,
    #[serde(skip)]
    native_fit_rows: BTreeSet<ImageId>,
    #[serde(skip)]
    native_captures: BTreeSet<looklab_schema::CaptureId>,
    #[serde(skip)]
    native_pooled_cap: bool,
    #[serde(skip)]
    published_pooled_cap: bool,
}

impl ControlEvidence {
    fn is_empty(&self) -> bool {
        self.native.is_empty() && self.recipe.is_empty()
    }
}

async fn record_pinned_eligibility(
    conn: &mut sqlx::SqliteConnection,
    outcome: model_store::PinnedFitOutcome<'_>,
    control: &BTreeMap<BodyRealizationId, ControlEvidence>,
    records: &[looklab_schema::CaptureEligibility],
) -> Result<()> {
    use looklab_schema::PinnedFitScope;
    let evidence = &control[outcome.subject];
    let mut captures = Vec::new();
    for eligibility in records {
        let image = evidence.fit_rows.get(eligibility.image).ok_or_else(|| {
            WorkerError::Data("fit capture index is outside admitted images".into())
        })?;
        let native = evidence.native_fit_rows.contains(image);
        if (outcome.scope == PinnedFitScope::Recipe) == native {
            continue;
        }
        captures.push((
            ImageRef::new(image.as_str()).map_err(model_store::StoreError::from)?,
            eligibility,
        ));
    }
    model_store::record_pinned_fit_outcome(conn, outcome, captures).await?;
    Ok(())
}

async fn record_conditional_eligibility(
    conn: &mut sqlx::SqliteConnection,
    digest: Sha256Hex,
    control: &BTreeMap<BodyRealizationId, ControlEvidence>,
    fit: &looklab_fit::hierarchical::RealizationFit,
    completed: bool,
    now: i64,
) -> Result<()> {
    use looklab_schema::PinnedFitScope;
    for parameters in &fit.realizations {
        record_pinned_eligibility(
            conn,
            model_store::PinnedFitOutcome {
                subject: &parameters.id,
                target: &parameters.target,
                scope: PinnedFitScope::Realization,
                fit_digest: digest,
                waiting: parameters.native_not_fitted,
                completed,
                created_at: now,
            },
            control,
            &parameters.capture_eligibility,
        )
        .await?;
        let evidence = &control[&parameters.id];
        let waiting = if evidence.fit_rows.len() > evidence.native_fit_rows.len() {
            parameters.not_fitted
        } else {
            None
        };
        record_pinned_eligibility(
            conn,
            model_store::PinnedFitOutcome {
                subject: &parameters.id,
                target: &parameters.target,
                scope: PinnedFitScope::Recipe,
                fit_digest: digest,
                waiting,
                completed,
                created_at: now,
            },
            control,
            &parameters.capture_eligibility,
        )
        .await?;
    }
    Ok(())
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    input_fingerprint: Option<Sha256Hex>,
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
    holdout: BTreeMap<ImageId, crate::pool::HoldoutUnit>,
}

/// Dispatch dirty and explicitly requested fit work.
pub async fn run(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    bodies: &[UploadBodyId],
    ownership: &JobOwnership,
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    if config.native_endpoint.is_some() {
        return certify_historical_component(db_pool, config, bodies).await;
    }
    let outcomes = scoped_work::dispatch(db_pool, config, bodies, None).await?;
    restore_superseded_experimental(db_pool, bodies, ownership).await?;
    Ok(outcomes)
}

async fn restore_superseded_experimental(
    pool: &SqlitePool,
    bodies: &[UploadBodyId],
    ownership: &JobOwnership,
) -> Result<()> {
    let mut conn = pool.acquire().await?;
    let selected: Vec<String> = sqlx::query_scalar(
        "SELECT superseded.id
         FROM model_effective_projections p
         JOIN model_superseded_realization_estimators s ON s.id = p.selected_candidate_id
         JOIN model_realization_revisions superseded ON superseded.id = s.id
         WHERE p.\"use\" = ? AND p.capability = ? AND p.scope_key = ? AND p.invalidated_reason = ?",
    )
    .bind(ProjectionUse::ExperimentalMatch.as_str())
    .bind(QualificationCapability::NativePrediction.as_str())
    .bind(ScopeKey::all().as_str())
    .bind(looklab_schema::InvalidationReason::Superseded.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut repairs = Vec::new();
    for id in selected {
        let id = RealizationRevisionId::new(id).map_err(model_store::StoreError::from)?;
        let Some(revision) = model_store::realization_revision(&mut conn, &id).await? else {
            continue;
        };
        if !bodies.is_empty() && !bodies.contains(&revision.subject.body) {
            continue;
        }
        let subject = SubjectKey::for_realization(&revision.subject);
        let candidates = model_store::realization_revisions(&mut conn, Some(&subject)).await?;
        let Some(replacement) = candidates.into_iter().rev().find(|candidate| {
            candidate.target == revision.target
                && matches!(
                    candidate.estimator,
                    RealizationEstimator::FamilyUpdate | RealizationEstimator::ComponentJoint
                )
                && candidate.selectable_candidate()
        }) else {
            continue;
        };
        let generation = model_store::pending_generation(&mut conn, &subject).await?;
        let anchor = model_store::subject_state(
            &mut conn,
            &SubjectKey::for_family(&replacement.target.family),
        )
        .await?
        .and_then(|state| state.anchor_revision);
        let candidate = ModelVersionId::BodyRealization {
            realization: looklab_schema::BodyRealizationVersionId {
                realization: replacement.subject,
                version: replacement.version,
                target: replacement.target.clone(),
            },
        };
        repairs.push((subject, candidate, replacement.target, generation, anchor));
    }
    drop(conn);
    for (subject, candidate, target, generation, anchor) in repairs {
        select_experimental(
            pool,
            ownership,
            &subject,
            &candidate,
            &target,
            generation,
            anchor,
            now_unix(),
        )
        .await?;
    }
    Ok(())
}

/// Bypasses the unchanged-fingerprint shortcut for moderator revert requests.
pub async fn run_forced(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    _ownership: &JobOwnership,
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    let requests = db::pending_refit_requests(db_pool).await?;
    let looks: BTreeSet<LookSlug> = requests
        .iter()
        .map(|request| request.look.clone())
        .collect();
    let outcomes = scoped_work::dispatch(db_pool, config, &[], Some(&looks)).await?;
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
         LEFT JOIN model_fit_dispatched d ON d.subject_key = p.subject_key
         WHERE p.generation > MAX(COALESCE(c.generation, 0), COALESCE(d.generation, 0))",
    )
    .fetch_all(&mut *tx)
    .await?;
    let due: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM model_calibration_schedule WHERE active = 1 AND next_due <= ?
            AND NOT (COALESCE(waiting_reason = 'uncertified', 0) AND checkpoint IS NULL))
            AND NOT EXISTS(SELECT 1 FROM jobs WHERE kind = 'calibration_release' AND status IN ('queued', 'running'))",
    ).bind(now).fetch_one(&mut *tx).await?;
    if pending.is_empty() && !due {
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
            !due && !requires_all && pending_bodies.iter().all(|body| bodies.contains(body))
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

struct NativeHoldoutInventory {
    units: usize,
    reserved_captures: BTreeMap<UploadBodyId, usize>,
}

fn native_holdout_inventory<'a>(
    pools: impl IntoIterator<Item = &'a LookPool>,
    identity: &crate::pool::HoldoutIdentity,
    partitions: &BTreeMap<(UploadBodyId, BodyRealizationId), Partition>,
) -> Result<NativeHoldoutInventory> {
    let mut units = BTreeSet::new();
    let mut captures: BTreeMap<UploadBodyId, BTreeSet<looklab_fit::CaptureId>> = BTreeMap::new();
    for pool in pools {
        let partition = &partitions[&(pool.body.clone(), pool.realization.clone())];
        for image in &pool.images {
            if image.role == EvidenceRole::Native && image.is_eligible() {
                let unit = identity.unit(image)?;
                if unit.is_reserved() && partition.assessment.contains(&evidence_group(image)?) {
                    captures
                        .entry(pool.body.clone())
                        .or_default()
                        .insert(image.capture_id());
                }
                units.insert(unit);
            }
        }
    }
    Ok(NativeHoldoutInventory {
        units: units.len(),
        reserved_captures: captures
            .into_iter()
            .map(|(body, captures)| (body, captures.len()))
            .collect(),
    })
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
    inventory: &NativeHoldoutInventory,
    now: i64,
) -> Result<()> {
    let count = inventory.units;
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
        let reserved = inventory
            .reserved_captures
            .get(&member.body)
            .copied()
            .unwrap_or(0);
        if reserved < 2 {
            let detail = format!(
                "{}: {count} independent holdout unit(s) exist; {reserved} independent reserved capture(s) are available on this body. At least two reserved captures in a colour/exposure cell are needed for support. Photos from the same contributor, camera body and capture month count as one holdout unit.",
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
    let reserved = inventory
        .reserved_captures
        .values()
        .copied()
        .max()
        .unwrap_or(0);
    if reserved < 2 {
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
        let detail = format!(
            "{bodies}: {count} independent holdout unit(s) exist; at most {reserved} independent reserved capture(s) are available on any one body. At least two reserved captures in a colour/exposure cell are needed for support. Photos from the same contributor, camera body and capture month count as one holdout unit."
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
    dispatched: PendingGeneration,
}

async fn observe_pending(db_pool: &SqlitePool) -> Result<Vec<PendingObservation>> {
    Ok(sqlx::query(
        "SELECT p.subject_key, s.body, s.family, p.generation, COALESCE(d.generation, 0) AS dispatched
         FROM model_pending_work p
         JOIN model_subjects s ON s.key = p.subject_key
         LEFT JOIN model_pending_consumption c ON c.subject_key = p.subject_key
         LEFT JOIN model_fit_dispatched d ON d.subject_key = p.subject_key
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
            dispatched: PendingGeneration::new(u64::try_from(row.try_get::<i64, _>("dispatched")?)
                .map_err(|error| sqlx::Error::Decode(Box::new(error)))?),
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

async fn certify_historical_component(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    requested: &[UploadBodyId],
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    let plans = discover_plans(db_pool, config, requested).await?;
    let groups = group_components(&plans);
    if groups.len() != 1
        || groups[0].len() < 2
        || plans
            .iter()
            .any(|plan| plan.members.is_empty() || !plan.nonmembers.is_empty())
    {
        return Err(WorkerError::Data(
            "native endpoint certification requires one free-family component without pinned realizations".to_owned(),
        ));
    }
    let mut pools = Vec::new();
    let mut targets = BTreeMap::new();
    let mut families = Vec::new();
    for plan in &plans {
        let previous = match &plan.head {
            Some(head) => Some(
                load_target_snapshot(db_pool, config, &plan.family, head.target.version).await?,
            ),
            None => None,
        };
        let next: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM look_versions WHERE look = ?",
        )
        .bind(plan.family.as_str())
        .fetch_one(db_pool)
        .await?;
        let target = FamilyTargetId {
            family: plan.family_id.clone(),
            version: u32::try_from(next)
                .ok()
                .and_then(TargetVersion::new)
                .ok_or_else(|| {
                    WorkerError::Data("historical fit target is out of range".to_owned())
                })?,
        };
        families.push(free_family(
            target.clone(),
            previous.as_ref().map(|snapshot| &snapshot.record),
        ));
        for member in &plan.members {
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
                targets.insert(member.realization.clone(), target.clone());
                pools.push((member.clone(), pool));
            }
        }
    }
    let mut modes = admit_calibration_pools(&mut pools)?;
    let scores = load_consistency_scores(db_pool, &pools).await?;
    let mut training = Vec::new();
    let mut partitions = BTreeMap::new();
    for (member, pool) in &pools {
        let partition = partition_pool(
            pool,
            &ModelSubject::BodyRealization {
                realization: member.realization.clone(),
            }
            .key(),
        )?;
        training.push(training_pool(pool, &partition)?);
        partitions.insert((member.body.clone(), member.realization.clone()), partition);
    }
    let params = TrustParams {
        support_sigma_exit: fit_options(config).support_sigma_exit,
        ..TrustParams::default()
    };
    let roots = roots::load_family(&training, &scores)?;
    let weighted = weights::weigh_family(&training, &params, &roots.weights, &scores)?;
    let contributors = weights::family_contributor_index(&training, &scores);
    let participating = pools
        .iter()
        .filter(|(_, pool)| !weighted.body_entries_native(pool).is_empty())
        .map(|(member, _)| (member.body.clone(), member.realization.clone()))
        .collect();
    let mut lineage = load_lineage(db_pool, config, &pools, &participating).await?;
    rebind_lineage_modes(&mut lineage, &mut modes)?;
    let endpoint = StoredNativeEndpoint::load(
        config
            .native_endpoint
            .as_deref()
            .expect("historical endpoint path"),
    )?
    .rebind(&mut modes)?;
    let BuiltBodies {
        bodies, mut modes, ..
    } = build_bodies(
        &pools,
        &weighted,
        &contributors,
        &targets,
        &partitions,
        &modes,
    )?;
    if let Some(designation) =
        component_designation(db_pool, bodies.iter().map(|body| &body.id)).await?
    {
        apply_designation(
            db_pool,
            config,
            &designation,
            &mut lineage,
            &bodies,
            &mut modes,
        )
        .await?;
    }
    let mut options = hier_options(config, &lineage, &bodies, None, BodyPin::Free);
    let input = HierInput { families, bodies };
    let mut conn = db_pool.acquire().await?;
    for realization in input.bodies.iter().flat_map(|body| &body.realizations) {
        if let Some(version) = model_store::firmware_reference(&mut conn, &realization.id).await? {
            options.firmware_references.insert(
                realization.id.clone(),
                FirmwareId {
                    body: realization.id.body.clone(),
                    epoch: realization.id.epoch,
                    version,
                },
            );
        }
    }
    drop(conn);
    log_fit_input(&input);
    let fit = certify_native_endpoint(&input, &options, &endpoint)?;
    log_fit_result(&fit.diagnostics, fit.numerically_publishable());
    Ok(Vec::new())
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
    let plans = discover_plans(db_pool, config, bodies).await?;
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

async fn discover_plans(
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
    Ok(plans)
}

#[allow(clippy::too_many_arguments)]
async fn fit_pinned_family(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    plan: &FamilyPlan,
    request: &FamilyJob,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
) -> Result<(
    Vec<(UploadBodyId, LookSlug, RefitOutcome)>,
    Vec<TouchedEpoch>,
)> {
    let FamilyJob {
        calibration, force, ..
    } = *request;
    let server_job = ownership.server_id();
    let sources = source_identity::sources().storage();
    let subject = SubjectKey::for_family(&plan.family_id);
    let (observed_pending, release_calibration, mut stored_calibration) = {
        let mut conn = db_pool.acquire().await?;
        let observed = model_store::pending_generation(&mut conn, &subject).await?;
        let (release, payload) = scoped_work::load(&mut conn, config, calibration)
            .await?
            .ok_or_else(|| {
                WorkerError::Data("current calibration artifact is missing".to_owned())
            })?;
        (observed, release, payload)
    };
    let root_inventory = root_context::load_family_inventory(db_pool, &plan.family).await?;
    let designation_history =
        if release_calibration.lane == looklab_schema::CalibrationLane::Experimental {
            Vec::new()
        } else {
            let mut conn = db_pool.acquire().await?;
            admin::gauge_designations(&mut conn).await?
        };
    let designation = if release_calibration.lane == looklab_schema::CalibrationLane::Experimental {
        None
    } else {
        let designation = designation_history.iter().rev().find(|designation| {
            stored_calibration
                .modes
                .contains_key(&designation.reference.body)
        });
        let pinned = designation_history.iter().find(|designation| {
            Some(designation.id) == release_calibration.provenance.gauge_designation
        });
        if designation.map(|designation| &designation.reference)
            != pinned.map(|designation| &designation.reference)
        {
            return Ok((Vec::new(), Vec::new()));
        }
        designation.cloned()
    };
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
            member_pools.push((member.clone(), eligible_native_only(&pool)));
        }
    }
    if member_pools.is_empty() {
        ack_subject_generation(db_pool, &subject, request.generation, now_unix()).await?;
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

    if admitted_scoring_pending(
        db_pool,
        member_pools.iter().map(|(member, pool)| (member, pool)),
    )
    .await?
    {
        ack_subject_generation(db_pool, &subject, request.generation, now_unix()).await?;
        return Ok((
            component_unavailable(&[plan], QUALIFIED_SCORING_PENDING),
            Vec::new(),
        ));
    }
    let scores = apply_consistency_scores(db_pool, &mut member_pools).await?;

    admit_calibration_pools(&mut member_pools)?;
    let identity = crate::pool::HoldoutIdentity::load(&mut *db_pool.acquire().await?).await?;
    let partitions = member_pools
        .iter()
        .map(|(member, pool)| {
            Ok((
                (member.body.clone(), member.realization.clone()),
                scoped_work::reserved_partition(pool, &identity)?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let inventory = native_holdout_inventory(
        member_pools.iter().map(|(_, pool)| pool),
        &identity,
        &partitions,
    )?;
    {
        let mut conn = db_pool.acquire().await?;
        let names = body_display_names(snapshot_root, &plan.members);
        note_missing_capture_groups(
            &mut conn,
            &plan.family_id,
            &plan.members,
            &names,
            &inventory,
            now_unix(),
        )
        .await?;
    }
    if inventory.units == 0 {
        ack_subject_generation(db_pool, &subject, request.generation, now_unix()).await?;
        return Ok((
            plan.members
                .iter()
                .map(|member| {
                    (
                        member.body.clone(),
                        plan.family.clone(),
                        RefitOutcome::Unavailable("no eligible native images remain".to_owned()),
                    )
                })
                .collect(),
            Vec::new(),
        ));
    }

    let mut observed_evidence = crate::pool::EvidenceObservation::merge(
        member_pools.iter().map(|(_, pool)| &pool.observation),
    )?;
    let training_pools = member_pools
        .iter()
        .map(|(member, pool)| {
            training_pool(
                pool,
                &partitions[&(member.body.clone(), member.realization.clone())],
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let prepared_modes = scoped_work::align_modes(
        body_modes_for_pools(&training_pools)?,
        &stored_calibration.modes,
    );
    let params = TrustParams {
        support_sigma_exit: fit_options(config).support_sigma_exit,
        ..TrustParams::default()
    };
    let mut roots = if root_inventory.state.is_bound() {
        roots::load_family(&training_pools, &scores)?
    } else {
        roots::load_family_legacy_gate(&training_pools, &scores)?
    };
    let weighted = weights::weigh_family(&training_pools, &params, &roots.weights, &scores)?;
    let contributors = weights::family_contributor_index(&training_pools, &scores);
    let mut holdout_contributors = contributors.clone();
    let reserved_holdouts = reserved_holdouts(
        &member_pools,
        &partitions,
        &identity,
        &prepared_modes,
        &params,
        &roots.weights,
        &scores,
        &mut holdout_contributors,
    )?;
    stored_calibration.pin.log_sigma =
        scoped_work::local_sigma(&stored_calibration.sigma, &holdout_contributors);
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
    let mut target_deps = target_dependencies(
        config,
        plan,
        &member_pools,
        &roots,
        snapshot_version,
        &options,
        &partitions,
        BodyStateStage::Native,
        EvidenceDependencyPartition::TrainingAndReserved,
    )?;
    target_deps.push(model_store::calibration_dependency(calibration));
    if root_inventory.state.is_bound() {
        for root in &root_inventory.roots {
            let id = looklab_schema::RootAdmissionRef::new(root.admission.id.as_str())
                .map_err(|error| WorkerError::Data(error.to_string()))?;
            target_deps.push(DependencyRef::required(
                DependencyKind::RootAdmission,
                DependencyTarget::root_admission(&id),
            ));
        }
        target_deps.sort();
        target_deps.dedup();
    }
    let mut split_deps = {
        let mut dependencies = target_deps.clone();
        dependencies.extend(crate::pool::stage_dependencies(
            &training_pools,
            crate::pool::EvidenceStage::Native,
        ));
        dependencies.sort();
        dependencies.dedup();
        dependencies
    };
    let mut all = weighting.clone();
    all.extend(prefit_native.iter().cloned());
    all.extend(target_deps.iter().cloned());
    all.extend(split_deps.iter().cloned());
    crate::pool::complete_observation(db_pool, &mut observed_evidence, &all).await?;
    let target_snapshot = observed_evidence.snapshot_for(&target_deps)?;
    let mut split_snapshot = observed_evidence.snapshot_for(&split_deps)?;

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
    let BuiltBodies {
        bodies: bodies_data,
        modes: body_modes,
        admitted,
        control: control_evidence,
    } = build_bodies(
        &member_pools,
        &weighted,
        &contributors,
        &targets,
        &partitions,
        &prepared_modes,
    )?;
    drop(weighted);
    if bodies_data.is_empty() {
        ack_subject_generation(db_pool, &subject, request.generation, now_unix()).await?;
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
    let reanchor = reanchor_pending(
        db_pool,
        designation.as_ref(),
        &designation_history,
        &plan.family,
        previous.as_ref(),
    )
    .await?;
    let shift = if reanchor {
        scoped_work::family_gauge_shift(db_pool, config, plan, designation.as_ref()).await?
    } else {
        None
    };
    let firmware_references = resolve_firmware_references(
        db_pool,
        config,
        &bodies_data,
        member_pools
            .iter()
            .map(|(member, pool)| (plan, member, pool)),
    )
    .await?;
    let fingerprint = format!(
        "{calibration}/{}",
        standalone_family_fingerprint(
            plan,
            &member_pools,
            &training_pools,
            &roots,
            &scores,
            &options,
            &identity,
        )
        .map(|fingerprint| firmware_reference_fingerprint(&fingerprint, &firmware_references))?
    );
    let numerical_fingerprint =
        Sha256Hex::from_bytes(Sha256::digest(fingerprint.as_bytes()).into());
    {
        let mut conn = db_pool.acquire().await?;
        if scoped_work::family_blocked(&mut conn, &plan.family_id, numerical_fingerprint).await? {
            ack_pending(&mut conn, &subject, request.generation, now_unix()).await?;
            return Ok((Vec::new(), Vec::new()));
        }
    }
    let projection_pools = training_pools;
    let prior_attempt = {
        let mut conn = db_pool.acquire().await?;
        model_store::fit_attempt(&mut conn, &subject).await?
    };
    if !force && !reanchor && prior_attempt.is_none() && {
        let mut conn = db_pool.acquire().await?;
        model_store::pool_fingerprint(&mut conn, &subject)
            .await?
            .as_deref()
            == Some(fingerprint.as_str())
            && root_context::family_gate_current(&mut conn, &root_inventory).await?
    } {
        ack_subject_generation(db_pool, &subject, request.generation, now_unix()).await?;
        return Ok((Vec::new(), Vec::new()));
    }
    let checkpoint = prior_attempt
        .as_ref()
        .and_then(|attempt| attempt.states.get(FAMILY_BLOCK))
        .and_then(|checkpoint| serde_json::from_str::<StoredCheckpoint>(checkpoint.as_str()).ok());
    let same_input = checkpoint
        .as_ref()
        .is_some_and(|checkpoint| checkpoint.input_fingerprint == Some(numerical_fingerprint));
    let resume = checkpoint
        .filter(|checkpoint| {
            checkpoint
                .input_fingerprint
                .is_none_or(|fingerprint| fingerprint == numerical_fingerprint)
        })
        .map(|checkpoint| checkpoint.state)
        .filter(|state| same_input || state.generation.resumable());
    let mut hier_options = hier_options(
        config,
        &Lineage::default(),
        &bodies_data,
        resume,
        BodyPin::Free,
    );
    hier_options.reserved_holdouts = reserved_holdouts;
    let mut input = HierInput {
        families: vec![family_data],
        bodies: bodies_data,
    };
    let uses_calibration_origin = scoped_work::bind_capture_pins(
        &mut hier_options,
        &input,
        &stored_calibration.captures,
        &stored_calibration.origin_sets,
        &stored_calibration.capture_gauges,
    );
    hier_options.firmware_references = firmware_references;
    target = reserve_fit_targets(db_pool, &[plan], &mut input, now_unix())
        .await?
        .remove(&plan.family)
        .expect("every plan has a target");
    log_fit_input(&input);
    let fit = if same_input {
        fit_family_update(&input, &hier_options, &stored_calibration.pin)
    } else {
        fit_with_checkpoint(&input, &mut hier_options, |input, options| {
            fit_family_update(input, options, &stored_calibration.pin)
        })
    };
    let settle_terminal = async || {
        let now = now_unix();
        let mut tx = model_store::begin_immediate(db_pool).await?;
        if scoped_work::lease_current(&mut tx, ownership, now).await? {
            model_store::clear_fit_attempt(&mut tx, &subject).await?;
            model_store::record_pool_fingerprint(&mut tx, &subject, &fingerprint, now).await?;
            ack_pending(&mut tx, &subject, observed_pending, now).await?;
            tx.commit().await?;
        }
        Ok::<_, WorkerError>(())
    };
    let evaluated = match fit {
        Ok(NativeAttempt::Certified(fit)) => fit,
        Ok(NativeAttempt::NotFitted(not_fitted)) => {
            settle_terminal().await?;
            return Ok((
                plan.members
                    .iter()
                    .map(|member| {
                        (
                            member.body.clone(),
                            plan.family.clone(),
                            RefitOutcome::NotFitted(not_fitted.reason),
                        )
                    })
                    .collect(),
                Vec::new(),
            ));
        }
        Ok(NativeAttempt::Unfinished(state, progress)) => {
            scoped_work::record_family_checkpoint(
                db_pool,
                ownership,
                plan,
                &FamilyJob {
                    generation: observed_pending,
                    ..request.clone()
                },
                *state,
                progress,
                &target_deps,
                numerical_fingerprint,
            )
            .await?;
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
        Err(looklab_fit::FitError::CalibrationPin { body, cause }) => {
            let mut tx = model_store::begin_immediate(db_pool).await?;
            model_store::note_calibration_change(
                &mut tx,
                &body,
                release_calibration.lane,
                now_unix(),
            )
            .await?;
            tx.commit().await?;
            return Ok((
                component_unavailable(&[plan], &cause.to_string()),
                Vec::new(),
            ));
        }
        Err(looklab_fit::FitError::NoImages | looklab_fit::FitError::NoNativeImages) => {
            settle_terminal().await?;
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
            settle_terminal().await?;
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
        Err(error) if crate::error::terminal_fit_error(&error) => {
            settle_terminal().await?;
            return Err(WorkerError::Fit(error));
        }
        Err(error) => return Err(error.into()),
    };
    let fit = evaluated.fit;
    let now = now_unix();
    log_fit_result(&fit.diagnostics, fit.numerically_publishable());
    if !fit.numerically_publishable() {
        settle_terminal().await?;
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
        scoped_work::clear_family_blocker(&mut conn, &plan.family_id).await?;
    }

    let family = fit
        .family_of(&plan.family_id)
        .ok_or_else(|| WorkerError::Data("the hierarchical fit produced no family".to_owned()))?;
    let origin = if uses_calibration_origin {
        let (set, sd) = stored_calibration
            .origin_sets
            .iter()
            .find(|set| {
                set.families
                    .iter()
                    .any(|member| member.family == plan.family_id)
            })
            .and_then(|set| set.sd.map(|sd| (set, sd)))
            .ok_or_else(|| {
                WorkerError::Data("calibration lacks exposure reference uncertainty".to_owned())
            })?;
        PublishedExposureOrigin {
            sd,
            set: exposure_origin_set(calibration, &set.families),
        }
    } else {
        PublishedExposureOrigin {
            sd: family.probes.exposure_origin_sd.ok_or_else(|| {
                WorkerError::Data("family fit lacks exposure reference uncertainty".to_owned())
            })?,
            set: local_exposure_origin_set(&target),
        }
    };
    let gauge = &stored_calibration.pin.gauge;
    let gauge_value = gauge_value(&stored_calibration.pin.bodies, gauge);
    let candidate = candidate_estimates(
        &family.look,
        &family.probes,
        family.output_space,
        family.clip_k,
        Some(origin),
    );
    let candidate_probes = stored_probes(&family.look, &family.probes);
    let candidate_operand = FamilyOperand {
        target: target.clone(),
        look: &family.look,
        gauge: gauge_value,
        wb_reference: UploadBodyId::new(gauge.designated.as_str())
            .ok()
            .and_then(|body| {
                let wb = stored_calibration
                    .modes
                    .get(&body)?
                    .wb
                    .get(&gauge.wb_mode)?;
                Some(crate::root_context_binding::wb_reference(&body, wb))
            })
            .ok_or_else(|| "candidate has no pinned WB reference".to_owned()),
    };
    let previous_operand = previous
        .as_ref()
        .map(|snapshot| saved_family_operand(&plan.family_id, snapshot));
    let (mut gate, anchor_id, published_gated, gauge_use, bound_decision) =
        match (&designation, &previous) {
            (Some(designation), Some(snapshot)) if reanchor => {
                let decision = BoundRootDecision::prepare(
                    db_pool,
                    config,
                    &root_inventory,
                    &candidate_operand,
                    previous_operand.as_ref(),
                    None,
                    false,
                )
                .await?;
                let (gate, published_gated, gauge_use) = reanchor_release(
                    &params,
                    designation,
                    shift.as_ref(),
                    snapshot,
                    &candidate,
                    roots.observations.clone(),
                    gauge_value,
                    decision.as_ref().map(|decision| &decision.input),
                )?;
                (
                    gate,
                    target.version.get(),
                    published_gated,
                    Some(gauge_use),
                    decision,
                )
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
                    return migration_outcome(db_pool, plan, &target, snapshot.record.version)
                        .await;
                }
                let previous_probes = match &previous {
                    Some(snapshot) => stored_estimates(
                        &snapshot.look,
                        &snapshot.record,
                        gauge_value,
                        family.clip_k,
                    )?,
                    None => candidate.clone(),
                };
                let anchor_probes = match &anchor {
                    Some(snapshot) => stored_estimates(
                        &snapshot.look,
                        &snapshot.record,
                        gauge_value,
                        family.clip_k,
                    )?,
                    None => previous_probes.clone(),
                };
                let anchor_id = anchor_version.unwrap_or(target.version.get());
                let gated = gated_since_anchor(previous.as_ref(), anchor_id, &anchor_probes)
                    .for_transition(&candidate, &previous_probes);
                let mut published_gated = if anchor_id == target.version.get() {
                    GatedUnion::at_anchor(&candidate)
                } else {
                    gated.clone()
                };
                published_gated.include(&candidate);
                let anchor_operand = anchor
                    .as_ref()
                    .map(|snapshot| saved_family_operand(&plan.family_id, snapshot));
                let decision = BoundRootDecision::prepare(
                    db_pool,
                    config,
                    &root_inventory,
                    &candidate_operand,
                    previous_operand.as_ref(),
                    anchor_operand.as_ref(),
                    previous.is_some() || anchor.is_some(),
                )
                .await?;
                let gate_input = GateInput {
                    candidate: candidate.clone(),
                    previous: previous_probes,
                    anchor: anchor_probes,
                    root_observations: roots.observations.clone(),
                    gated_since_anchor: gated,
                };
                let gate = match &decision {
                    Some(decision) => gate_release_bound(&params, &gate_input, &decision.input),
                    None => gate_release(&params, &gate_input),
                };
                let gauge_use = designation.as_ref().map(|designation| GaugeDesignationUse {
                    designation: designation.id,
                    reanchor: None,
                });
                (gate, anchor_id, published_gated, gauge_use, decision)
            }
        };
    if let Some(decision) = &bound_decision {
        decision.attach(&mut gate);
    }
    tracing::info!(
        family = %plan.family,
        version = target.version.get(),
        passed = gate.passed,
        reanchor = gate.kind == GateKind::ReAnchor,
        "release gate"
    );
    if !gate.passed {
        let mut tx = model_store::begin_immediate(db_pool).await?;
        if !root_context::assert_current(&mut tx, &root_inventory).await?
            || scoped_work::family_pin(&mut tx, plan).await? != Some(calibration)
            || (release_calibration.lane != looklab_schema::CalibrationLane::Experimental
                && component_designation_conn(&mut tx, stored_calibration.modes.keys())
                    .await?
                    .map(|current| current.id)
                    != designation.as_ref().map(|current| current.id))
            || model_store::family_head(&mut tx, &plan.family_id)
                .await?
                .as_ref()
                .map(|head| &head.target)
                != plan.head.as_ref().map(|head| &head.target)
            || !model_store::execution_current(
                &mut tx,
                lease(ownership, &server_job),
                &source_identity::sources().storage(),
                &target_deps,
                &target_snapshot,
            )
            .await?
        {
            return Ok((Vec::new(), Vec::new()));
        }
        if let Some(decision) = &bound_decision {
            decision.record(&mut tx, &root_inventory).await?;
        }
        root_context::mark_family_gate_evaluated(&mut tx, &root_inventory).await?;
        admin::insert_gate_failure_conn(
            &mut tx,
            &plan.family,
            target.version.get(),
            &gate_failure_json(&gate, gauge_use.as_ref())?,
            now,
        )
        .await?;
        model_store::record_pool_fingerprint(&mut tx, &subject, &fingerprint, now).await?;
        ack_pending(&mut tx, &subject, observed_pending, now).await?;
        tx.commit().await?;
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
    let endpoint_bytes = match evaluated.endpoint.to_bytes() {
        Ok(bytes) => bytes,
        Err(error) => {
            settle_terminal().await?;
            return Err(WorkerError::Fit(error));
        }
    };

    let mut summary = provenance_summary(
        family,
        &member_pools,
        anchor_id,
        &roots,
        snapshot_version,
        now,
    )?;
    let training_bodies: BTreeSet<_> = family
        .provenance
        .iter()
        .map(|member| &member.body)
        .collect();
    let diagnostics = prepare_member_diagnostics(
        db_pool,
        config,
        plan,
        &target,
        &member_pools,
        &fit,
        (training_bodies.len() >= 2).then_some(&body_modes),
        snapshot_version,
        now,
    )
    .await?;
    if training_bodies.len() >= 2 {
        let reference_by_body: BTreeMap<_, _> = diagnostics
            .iter()
            .map(|diagnostic| {
                (
                    &diagnostic.record.subject.body,
                    (
                        diagnostic.record.probes.as_slice(),
                        &diagnostic.reference_probes,
                    ),
                )
            })
            .collect();
        let probes: Option<Vec<_>> = training_bodies
            .iter()
            .map(|body| reference_by_body.get(body).copied())
            .collect();
        summary.cross_body_agreement_unassessed = probes
            .as_deref()
            .and_then(crate::model_assessment::diagnostics::cross_body_unassessed);
    }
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
        Some(origin),
    )?;
    let release = ReleaseRecord {
        version: target.version.get(),
        gauge: gauge_value,
        gauge_convention: GaugeConvention::Relative,
        anchor: anchor_id,
        clip_k: family.clip_k,
        output_space: family.output_space,
        probes: candidate_probes,
        exposure_origin_sd: Some(origin.sd),
        exposure_origin_set: Some(origin.set),
        gated_since_anchor: published_gated,
        converged: fit.diagnostics.converged,
        gate: Some(gate.clone()),
        approximation_p95: None,
        target: ReleaseTarget::Fitted,
        held_out_refit: HeldOutRefit::of(family.held_out),
        holdout_measurements: Some(family.holdout_measurements.clone()),
        gauge_designation: gauge_use,
        provenance: summary.clone(),
        created_at: now,
    };
    let safety = CandidateSafety {
        numerical: SafetyCheck::Passed,
        release_gates: SafetyCheck::Passed,
    };
    let facts = release_facts(&admitted, &plan.members);
    let mut touched = Vec::new();
    let mut candidates: Vec<(ModelSubject, ModelVersionId)> = Vec::new();
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if !root_context::assert_current(&mut tx, &root_inventory).await?
        || scoped_work::family_pin(&mut tx, plan).await? != Some(calibration)
        || (release_calibration.lane != looklab_schema::CalibrationLane::Experimental
            && component_designation_conn(&mut tx, stored_calibration.modes.keys())
                .await?
                .map(|current| current.id)
                != designation.as_ref().map(|current| current.id))
    {
        return Ok((Vec::new(), Vec::new()));
    }
    if let Some(decision) = &bound_decision {
        decision.record(&mut tx, &root_inventory).await?;
        roots.admissions.extend(
            root_inventory
                .roots
                .iter()
                .map(|root| root.admission.id.clone()),
        );
        roots.admissions.sort();
        roots.admissions.dedup();
    }
    root_context::mark_family_gate_evaluated(&mut tx, &root_inventory).await?;
    let published = match publish_target(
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
        Some(calibration),
        now,
    )
    .await
    {
        Ok(published) => published,
        Err(WorkerError::Admin(admin::AdminError::RootRevoked(_))) => {
            tx.rollback().await?;
            return Ok((Vec::new(), Vec::new()));
        }
        Err(error) => return Err(error),
    };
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
    let body_versions = scoped_work::body_versions(
        &mut tx,
        calibration,
        plan.members.iter().map(|member| &member.body),
    )
    .await?;
    let noise = contributor_noise(&contributors, &evaluated.native_log_sigma);
    for (member, pool) in &member_pools {
        let partition = partitions
            .get(&(member.body.clone(), member.realization.clone()))
            .expect("every member has a partition");
        let membership = membership(pool, partition)?;
        let (native_version, _) = persist_realization(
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
            &[],
            RealizationWrites::Native,
            Some((&noise, &noise)),
            safety,
            now,
        )
        .await?;
        if let Some(published) = body_versions.get(&member.body) {
            touched.push(TouchedEpoch {
                body: member.body.clone(),
                epoch: member.realization.epoch.get(),
                snapshot_version,
                snapshot_root: snapshot_root.to_owned(),
                published_state_version: published.published,
            });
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
    record_pinned_fit_inputs(
        &mut tx,
        config,
        family,
        &fit,
        noise,
        &observed_evidence.native_contributors,
        now,
    )
    .await?;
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
    model_store::record_pool_fingerprint(&mut tx, &subject, &fingerprint, now).await?;
    sqlx::query("INSERT INTO model_family_native_endpoints
        (family, target_version, calibration_id, native_fingerprint, endpoint, previous_support) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(target.family.as_str()).bind(i64::from(target.version.get()))
        .bind(calibration.to_hex()).bind(&fingerprint).bind(endpoint_bytes)
        .bind(serde_json::to_string(&input.families[0].previous_support)?)
        .execute(&mut *tx).await?;
    scoped_work::fan_out_family(&mut tx, plan, &target, now).await?;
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
        for ((member, _), pool) in member_pools.iter().zip(&projection_pools) {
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
    ack_subject_generation(db_pool, &subject, observed_pending, now).await?;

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
    partitions: &BTreeMap<(UploadBodyId, BodyRealizationId), Partition>,
    transform: Option<&[u8]>,
    snapshot_version: u64,
) -> Result<String> {
    let base = subject_fingerprint(
        subject,
        std::slice::from_ref(pool),
        &RootData::default(),
        target,
        &options.fit,
        partitions,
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
    reference_probes: crate::model_assessment::diagnostics::ReferenceProbes,
}

struct SharedDiagnosticAlignment<'a> {
    body: &'a BodyParameters,
    modes: &'a BodyModes,
}

#[allow(clippy::too_many_arguments)]
async fn prepare_member_diagnostics(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    member_pools: &[(ScopeMember, LookPool)],
    fit: &impl FitOutput,
    body_modes: Option<&BTreeMap<UploadBodyId, BodyModes>>,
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
                body_modes
                    .and_then(|modes| modes.get(&member.body))
                    .map(|modes| SharedDiagnosticAlignment { body, modes }),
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
    shared: Option<SharedDiagnosticAlignment<'_>>,
    now: i64,
) -> Result<Option<PreparedDiagnostic>> {
    let pool = crate::pool::build(
        db_pool,
        config,
        &member.body,
        &plan.family,
        &member.realization,
        &EvidenceScope::Experimental,
    )
    .await?;
    let identity = crate::pool::HoldoutIdentity::load(&mut *db_pool.acquire().await?).await?;
    let partition = scoped_work::reserved_partition(&pool, &identity)?;
    let full_pool = pool;
    let mut pool = training_pool(&full_pool, &partition)?;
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
    for (entry, mut fit) in entries.iter().zip(fits) {
        let image = &pool.images[entry.0];
        fit.holdout_group = partition
            .holdout
            .get(&image.image.id)
            .map(|unit| looklab_fit::HoldoutGroupId::new(unit.key()));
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
    let mut options = hier_options(
        config,
        &Lineage::default(),
        &input.bodies,
        None,
        BodyPin::Free,
    );
    bind_firmware_references(
        db_pool,
        config,
        &mut options,
        &input,
        [(plan, member, &full_pool)],
    )
    .await?;
    // A body without a transform file is reported elsewhere; the diagnostic
    // fingerprint must not turn it into a job failure.
    let transform = TransformDir::new(&config.transforms)
        .snapshot(&member.body)
        .ok();
    let partition_key = (member.body.clone(), member.realization.clone());
    let partitions = BTreeMap::from([(partition_key.clone(), partition)]);
    let fingerprint = diagnostic_fingerprint(
        &subject,
        &pool,
        target,
        &input,
        &options,
        &partitions,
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
        None,
    )?;
    let look_binding = store_binding(config, &document_bytes, ArtifactRole::Look)?;
    let clip_k = fit
        .native_realization_warm(&member.realization, target)
        .map_or(family.clip_k, |state| state.clip_k);
    let membership = membership(&pool, &partitions[&partition_key])?;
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
                groups.insert(identity.unit(image)?.group()?);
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
    let alignment = shared.and_then(|shared| {
        let mode = modes.exposure.get(&gauge.exposure_mode)?;
        let (shared_id, _) = shared.modes.exposure.iter().find(|(_, key)| *key == mode)?;
        let shared_xi = shared
            .body
            .exposure
            .iter()
            .find(|offset| offset.mode == *shared_id)
            .map_or(0.0, |offset| offset.offset);
        Some(libm::exp2(gauge_value - shared_xi))
    });
    let reference_probes = alignment.map_or_else(BTreeMap::new, |scale| {
        looklab_model::probes::v1()
            .probes
            .into_iter()
            .filter_map(|probe| {
                let xyz = probe.xyz.scale(scale);
                checked_appearance(&family.look, xyz).ok()?;
                let value = post_clip(
                    &family.look,
                    xyz,
                    family.output_space,
                    looklab_model::output::REFERENCE_CLIP_K,
                );
                value
                    .to_array()
                    .iter()
                    .all(|v| v.is_finite())
                    .then_some((probe.id, value))
            })
            .collect()
    });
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
            &partitions[&partition_key].assessment,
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
        reference_probes,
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
        ..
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
        realization_params_version: version.get(),
        control_response_version,
        clip_k: if clip_k.is_finite() && clip_k > 0.0 {
            clip_k
        } else {
            0.03
        },
        fit_sample_counts: None,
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
        charts: pool.charts.clone(),
        snapshot_version: pool.snapshot_version,
        data: pool.data.clone(),
        observation: pool.observation.clone(),
        consistency_snapshot: None,
    }
}

/// The native images a qualified fit may consume.
fn eligible_native_only(pool: &LookPool) -> LookPool {
    let mut native = native_only(pool);
    native.images.retain(|image| image.is_eligible());
    native
}

/// The standalone family fit identity over a plan's native training and reserved evidence.
fn standalone_family_fingerprint(
    plan: &FamilyPlan,
    member_pools: &[(ScopeMember, LookPool)],
    training_pools: &[LookPool],
    roots: &RootData,
    scores: &ConsistencyScores,
    options: &FitOptions,
    identity: &crate::pool::HoldoutIdentity,
) -> Result<String> {
    let subject = SubjectKey::for_family(&plan.family_id);
    let target = FamilyTargetId {
        family: plan.family_id.clone(),
        version: TargetVersion::new(1).expect("one is a positive target version"),
    };
    let native_pools: Vec<_> = training_pools.iter().map(eligible_native_only).collect();
    let mut native_partitions = BTreeMap::new();
    for (member, pool) in member_pools {
        native_partitions.insert(
            (member.body.clone(), member.realization.clone()),
            scoped_work::reserved_partition(pool, identity)?,
        );
    }
    let qualification = FitQualification::new(plan.cohort_report, plan.members.iter().cloned());
    let numerical_options = FitOptions {
        sweep_budget: 0.0,
        ..*options
    };
    let training = subject_fingerprint(
        &subject,
        &native_pools,
        roots,
        &target,
        &numerical_options,
        &native_partitions,
        &qualification,
        scores,
    )?;
    let mut hash = Sha256::new();
    hash.update(training.as_bytes());
    for (member, pool) in member_pools {
        let partition = &native_partitions[&(member.body.clone(), member.realization.clone())];
        for image in &pool.images {
            if image.role == EvidenceRole::Native
                && image.is_eligible()
                && partition.assessment.contains(&evidence_group(image)?)
            {
                let unit = identity.unit(image)?;
                if unit.is_reserved() {
                    hash_fit_image_identity(&mut hash, pool, image, scores)?;
                    hash.update(unit.key());
                }
            }
        }
    }
    Ok(db::hex(&hash.finalize()))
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

fn native_recipe_fallback(
    config: &WorkerConfig,
    revision: &model_store::StoredRealizationRevision,
) -> Result<looklab_fit::NativeRecipeFallback> {
    #[derive(Deserialize)]
    struct FitResume {
        crm: Option<ControlResponseModel>,
        state: ResponseState,
    }
    #[derive(Deserialize)]
    struct ResponseState {
        #[serde(default)]
        response_coefficients: Vec<f64>,
    }
    let binding = revision
        .artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::FitResume)
        .ok_or_else(|| WorkerError::Data("native realization fit resume is missing".to_owned()))?;
    let resume: FitResume = serde_json::from_slice(&read_blob(config, &binding.sha256)?)?;
    Ok(looklab_fit::NativeRecipeFallback {
        id: revision.subject.clone(),
        target: revision.target.clone(),
        state: RealizationWarmStart {
            clip_k: revision.clip_k,
            nuisances: Vec::new(),
            damping: 1e-3,
            response: resume.crm,
            coefficients: resume.state.response_coefficients,
        },
    })
}

fn schema_firmware_id(id: &FirmwareId) -> looklab_schema::FirmwareId {
    looklab_schema::FirmwareId {
        body: id.body.clone(),
        epoch: id.epoch,
        version: id.version.clone(),
    }
}

fn local_firmware_effective(
    report: &looklab_fit::LocalFirmwareReport,
) -> Vec<(FirmwareId, [f64; 2])> {
    if !report.entries.iter().any(|entry| {
        Some(&entry.firmware) == report.reference.as_ref() && entry.offset == Some([0.0; 2])
    }) {
        return Vec::new();
    }
    report
        .entries
        .iter()
        .filter_map(|entry| entry.offset.map(|offset| (entry.firmware.clone(), offset)))
        .collect()
}

fn local_firmware_scope(
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    member: &ScopeMember,
    pins: &PinnedFitInputs,
) -> Result<looklab_fit::LocalFirmwareScope> {
    if target.family != plan.family_id
        || member.realization.body != member.body
        || plan
            .members
            .iter()
            .any(|item| item.realization == member.realization)
        || !plan
            .nonmembers
            .iter()
            .any(|item| item.realization == member.realization)
        || pins
            .firmware
            .iter()
            .any(|(key, _)| key.family == target.family && key.realization == member.realization)
        || pins
            .firmware_references
            .iter()
            .any(|(id, _)| id == &member.realization)
    {
        return Err(WorkerError::Data(
            "invalid conditional local firmware ownership".into(),
        ));
    }
    Ok(looklab_fit::LocalFirmwareScope {
        target: target.clone(),
        realization: member.realization.clone(),
    })
}

fn validate_local_training_membership(realization: &RealizationData) -> Result<()> {
    for row in realization
        .images
        .iter()
        .filter(|row| row.image.intent == ImageIntent::Native)
    {
        if row.image.holdout_group.is_none() {
            return Err(WorkerError::Data(
                "local native training row lacks holdout membership".into(),
            ));
        }
        if row.firmware.body != realization.id.body || row.firmware.epoch != realization.id.epoch {
            return Err(WorkerError::Data(
                "native training firmware is outside the realization".into(),
            ));
        }
    }
    Ok(())
}

async fn bind_local_firmware_reference(
    conn: &mut sqlx::SqliteConnection,
    realization: &BodyRealizationId,
    counts: &BTreeMap<FirmwareId, usize>,
    now: i64,
) -> Result<Option<FirmwareId>> {
    if counts
        .keys()
        .any(|firmware| firmware.body != realization.body || firmware.epoch != realization.epoch)
    {
        return Err(WorkerError::Data(
            "local reference counts name another realization".into(),
        ));
    }
    let versions = counts
        .iter()
        .map(|(firmware, count)| (firmware.version.clone(), *count))
        .collect();
    Ok(
        model_store::bind_firmware_reference(conn, realization, &versions, now)
            .await?
            .into_version()
            .map(|version| FirmwareId {
                body: realization.body.clone(),
                epoch: realization.epoch,
                version,
            }),
    )
}

fn load_local_native_firmware(
    config: &WorkerConfig,
    revision: &model_store::StoredRealizationRevision,
    scope: &looklab_fit::LocalFirmwareScope,
) -> Result<Option<(Sha256Hex, looklab_fit::LocalFirmwareReport)>> {
    let binding = revision
        .artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::FitResume)
        .ok_or_else(|| WorkerError::Data("native firmware fit resume is missing".into()))?;
    let state =
        serde_json::from_slice::<PinnedFirmware>(&read_blob(config, &binding.sha256)?)?.state;
    let Some(report) = state.local_firmware else {
        return Ok(None);
    };
    if report.scope != *scope
        || state.firmware_reference != report.reference
        || revision.subject != scope.realization
        || revision.target != scope.target
    {
        return Err(WorkerError::Data(
            "native firmware predecessor scope or reference differs".into(),
        ));
    }
    let public = revision
        .artifacts
        .iter()
        .find(|artifact| artifact.role == ArtifactRole::RealizationParams)
        .ok_or_else(|| {
            WorkerError::Data("native firmware predecessor lacks public table".into())
        })?;
    let params: MatchRealizationParams =
        serde_json::from_slice(&read_blob(config, &public.sha256)?)?;
    validate_local_native_firmware_projection(scope, revision.version, &report, &params)?;
    Ok(Some((binding.sha256, report)))
}

async fn known_local_firmware_upstream_units(
    db_pool: &SqlitePool,
    identity: &crate::pool::HoldoutIdentity,
    target: &FamilyTargetId,
    body: &BodyStateRecord,
    calibration: looklab_schema::CalibrationVersionId,
    reserve: &[ReservedRealization],
) -> Result<BTreeSet<looklab_fit::HoldoutGroupId>> {
    let mut conn = db_pool.acquire().await?;
    let family_dependencies =
        model_store::dependencies(&mut conn, "family_head", &target.to_key()).await?;
    let mut images: BTreeSet<_> = family_dependencies
        .iter()
        .chain(&body.dependencies)
        .filter(|dep| dep.kind == DependencyKind::Image)
        .filter_map(|dep| ImageRef::new(dep.target.as_str()).ok())
        .collect();
    let mut captures = BTreeSet::new();
    let family_pin = model_store::family_calibration_pin(&mut conn, target).await?;
    let pins: BTreeSet<_> = family_pin
        .into_iter()
        .chain(std::iter::once(calibration))
        .collect();
    for pin in pins {
        if let Some(record) = model_store::calibration_version(&mut conn, pin).await? {
            images.extend(
                record
                    .evidence
                    .blobs
                    .iter()
                    .filter(|blob| blob.role != StoredEvidenceRole::Excluded)
                    .map(|blob| blob.image.clone()),
            );
            captures.extend(record.capture_ids);
        }
    }
    let mut units: BTreeSet<_> = identity
        .read_images(&mut conn, &body.body, &images)
        .await?
        .values()
        .map(|(unit, _)| looklab_fit::HoldoutGroupId::new(unit.key()))
        .collect();
    for tag in reserve.iter().flat_map(|reserved| &reserved.images) {
        if tag
            .image
            .capture_id
            .is_some_and(|id| captures.contains(&id))
        {
            units.extend(tag.image.holdout_group);
        }
    }
    Ok(units)
}

fn validate_local_native_firmware_projection(
    scope: &looklab_fit::LocalFirmwareScope,
    version: RealizationVersion,
    report: &looklab_fit::LocalFirmwareReport,
    params: &MatchRealizationParams,
) -> Result<()> {
    params
        .validate_native()
        .map_err(|error| WorkerError::Data(error.to_owned()))?;
    let effective = local_firmware_effective(report);
    if report.scope != *scope
        || params.realization.realization != scope.realization
        || params.realization.target != scope.target
        || params.realization.version != version
        || params.version != version.get()
        || params.family != scope.target
        || params.firmware_binding != Some(local_firmware_binding(report))
        || params.firmware.len() != effective.len()
        || effective.iter().any(|(id, offset)| {
            params.firmware_offset(Some(&schema_firmware_id(id))) != Ok(Some(*offset))
        })
    {
        return Err(WorkerError::Data(
            "native firmware predecessor public and private tables differ".into(),
        ));
    }
    Ok(())
}

async fn refresh_native_firmware_predecessor(
    db_pool: &SqlitePool,
    ownership: &JobOwnership,
    subject: &SubjectKey,
    observed_pending: PendingGeneration,
) -> Result<()> {
    let now = now_unix();
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if scoped_work::lease_current(&mut tx, ownership, now).await? {
        // Finish the blocked recipe request and let the existing pending-work
        // dispatcher run a fresh native generation (which can also fit recipes).
        ack_pending(&mut tx, subject, observed_pending, now).await?;
        model_store::note_evidence_arrival(&mut tx, subject, now).await?;
        tx.commit().await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn fit_pinned(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    member: &ScopeMember,
    observed_pending: PendingGeneration,
    phase: crate::jobs::RealizationPhase,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
) -> Result<(RefitOutcome, Vec<TouchedEpoch>)> {
    let subject = ModelSubject::BodyRealization {
        realization: member.realization.clone(),
    }
    .key();
    let target = target.clone();
    let recipe_only = phase == crate::jobs::RealizationPhase::Recipe;
    let (observed_anchor, prior_native) = {
        let mut conn = db_pool.acquire().await?;
        if model_store::component_fitted_realization(&mut conn, &subject, &target).await? {
            ack_pending(&mut conn, &subject, observed_pending, now_unix()).await?;
            return Ok((RefitOutcome::Skipped, Vec::new()));
        }
        let prior_native = model_store::realization_revisions(&mut conn, Some(&subject))
            .await?
            .into_iter()
            .rev()
            .find(|revision| {
                revision.target == target
                    && revision.selectable_candidate()
                    && revision
                        .artifacts
                        .iter()
                        .any(|binding| binding.role == ArtifactRole::NativeWarmState)
                    && revision.estimator == RealizationEstimator::Conditional
            });
        let anchor = model_store::subject_state(&mut conn, &SubjectKey::for_family(&target.family))
            .await?
            .and_then(|state| state.anchor_revision);
        (anchor, prior_native)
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
    let Some((fit_pin_hash, mut fit_pins)) =
        load_pinned_fit_inputs(db_pool, config, &target).await?
    else {
        ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
        return Ok((
            RefitOutcome::Unavailable(format!(
                "{target:?} needs a cold family refit to bind its numerical inputs"
            )),
            Vec::new(),
        ));
    };
    let (calibration, calibration_lane, stored, body_state) = {
        let mut conn = db_pool.acquire().await?;
        let Some(calibration) =
            scoped_work::conditional_calibration(&mut conn, &target, &member.body).await?
        else {
            return Ok((
                RefitOutcome::Unavailable("waiting for body calibration".to_owned()),
                Vec::new(),
            ));
        };
        let (release, stored) = scoped_work::load(&mut conn, config, calibration)
            .await?
            .ok_or_else(|| {
                WorkerError::Data("conditional calibration artifact is missing".to_owned())
            })?;
        let version = model_store::calibration_body_state(&mut conn, calibration, &member.body)
            .await?
            .ok_or_else(|| WorkerError::Data("body is missing from its calibration".to_owned()))?;
        let state = model_store::body_state(&mut conn, &member.body, version)
            .await?
            .ok_or_else(|| WorkerError::Data("conditional body state is missing".to_owned()))?;
        (calibration, release.lane, stored, state)
    };
    let local_scope = local_firmware_scope(plan, &target, member, &fit_pins)?;
    let prior_native = prior_native
        .filter(|revision| recipe_only && revision.body_state_version == body_state.version);
    let local_native = if recipe_only {
        prior_native
            .as_ref()
            .map(|revision| load_local_native_firmware(config, revision, &local_scope))
            .transpose()?
            .flatten()
    } else {
        None
    };
    if recipe_only && local_native.is_none() {
        refresh_native_firmware_predecessor(db_pool, ownership, &subject, observed_pending).await?;
        return Ok((
            RefitOutcome::Unavailable(
                "waiting for an exact native local firmware predecessor".into(),
            ),
            Vec::new(),
        ));
    }
    if let Some((_, report)) = &local_native {
        let durable =
            model_store::firmware_reference(&mut *db_pool.acquire().await?, &member.realization)
                .await?;
        if durable.as_ref()
            != report
                .reference
                .as_ref()
                .map(|reference| &reference.version)
        {
            refresh_native_firmware_predecessor(db_pool, ownership, &subject, observed_pending)
                .await?;
            return Ok((
                RefitOutcome::Unavailable(
                    "native firmware reference changed; waiting for a native conditional".into(),
                ),
                Vec::new(),
            ));
        }
    }
    fit_pins.log_sigma = stored.sigma;
    fit_pins.aliases = stored.aliases;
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
    let identity = crate::pool::HoldoutIdentity::load(&mut *db_pool.acquire().await?).await?;
    let partition = scoped_work::reserved_partition(&pool, &identity)?;
    let epoch = realization_epoch(&pool.resources.schema, &member.realization)?;
    pool.images.retain(|row| {
        crate::pool::physical_context(row).is_some()
            && crate::model_assessment::evidence::complete_combination(row, epoch).is_some()
    });
    let mut unrestricted = None;
    if let Some((_, report)) = &local_native {
        let supported: BTreeSet<_> = local_firmware_effective(report)
            .into_iter()
            .map(|(id, _)| id.version)
            .collect();
        if pool.images.iter().any(|row| {
            !row.contribution
                .firmware
                .parse::<looklab_schema::FirmwareVersion>()
                .is_ok_and(|version| supported.contains(&version))
        }) {
            unrestricted = Some(pool.clone());
        }
        pool.images.retain(|row| {
            row.contribution
                .firmware
                .parse::<looklab_schema::FirmwareVersion>()
                .is_ok_and(|version| supported.contains(&version))
        });
    }
    let mut members = [(member.clone(), pool)];
    admit_calibration_pools(&mut members)?;
    let [(_, mut pool)] = members;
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
    let partitions =
        BTreeMap::from([((member.body.clone(), member.realization.clone()), partition)]);
    let params = TrustParams {
        support_sigma_exit: fit_options(config).support_sigma_exit,
        ..TrustParams::default()
    };
    let lineage = Lineage {
        gauge: Some(load_saved_gauge(config, &body_state)?),
        ..Lineage::default()
    };
    let options = fit_options(config);
    let targets = BTreeMap::from([(member.realization.clone(), target.clone())]);
    let pinned = stored
        .pin
        .bodies
        .iter()
        .find(|pin| pin.id == member.body)
        .ok_or_else(|| WorkerError::Data("conditional body parameters are missing".to_owned()))?;
    let body_pin = BodyPin::Published(vec![BodyResume {
        id: member.body.clone(),
        state: BodyWarmStart {
            delta: pinned.transform.delta(),
            exposure: pinned.exposure.clone(),
            wb: pinned.wb.clone(),
        },
    }]);
    let previous_reference = if let Some((_, report)) = &local_native {
        report.reference.clone()
    } else {
        model_store::firmware_reference(&mut *db_pool.acquire().await?, &member.realization)
            .await?
            .map(|version| FirmwareId {
                body: member.realization.body.clone(),
                epoch: member.realization.epoch,
                version,
            })
    };
    let mut firmware_references: BTreeMap<_, _> = previous_reference
        .into_iter()
        .map(|reference| (member.realization.clone(), reference))
        .collect();
    let mut preflight_report = None;
    let mut preflight_arms = BTreeSet::new();
    let mut preflight_dependencies = Vec::new();
    // Establish arm eligibility on the provisional actual native population.
    // Rebuild all fit weights, caps, contributor indices and rows after removing
    // the ineligible arms, without repartitioning the durable reserve.
    let (
        training,
        roots,
        contributors,
        mut prepared_modes,
        holdout_contributors,
        reserved,
        mut bodies_data,
        body_modes,
        control_evidence,
    ) = loop {
        let training = training_pool(
            &pool,
            &partitions[&(member.body.clone(), member.realization.clone())],
        )?;
        let roots = roots::load(&training, &scores)?;
        let weighted = weights::weigh_family(
            std::slice::from_ref(&training),
            &params,
            &roots.weights,
            &scores,
        )?;
        let contributors = weights::contributor_index(&training, &scores);
        let prepared_modes =
            scoped_work::align_modes(body_modes_for_pools([&training])?, &stored.modes);
        let mut holdout_contributors = contributors.clone();
        let mut reserved = if recipe_only {
            Vec::new()
        } else {
            reserved_holdouts(
                std::slice::from_ref(&(member.clone(), pool.clone())),
                &partitions,
                &identity,
                &prepared_modes,
                &params,
                &roots.weights,
                &scores,
                &mut holdout_contributors,
            )?
        };
        let BuiltBodies {
            bodies: mut bodies_data,
            modes: body_modes,
            control: control_evidence,
            ..
        } = build_bodies(
            std::slice::from_ref(&(member.clone(), pool.clone())),
            &weighted,
            &contributors,
            &targets,
            &partitions,
            &prepared_modes,
        )?;
        if bodies_data.is_empty() {
            ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
            return Ok((
                RefitOutcome::Unavailable("no native evidence for conditional firmware".into()),
                Vec::new(),
            ));
        }
        if bodies_data.len() != 1
            || bodies_data[0].realizations.len() != 1
            || bodies_data[0].realizations[0].id != member.realization
            || bodies_data[0].realizations[0].target != target
        {
            return Err(WorkerError::Data(
                "conditional local firmware input is not the exact realization scope".into(),
            ));
        }
        let body = &mut bodies_data[0];
        if pinned.transform.version() != body.transform.version()
            || body
                .realizations
                .iter()
                .flat_map(|realization| &realization.images)
                .filter(|image| image.image.intent == ImageIntent::Native)
                .any(|image| {
                    !pinned
                        .exposure
                        .iter()
                        .any(|offset| offset.mode == image.image.exposure_mode)
                        || !pinned.wb.iter().any(|(class, _)| *class == image.wb_mode)
                })
        {
            let mut tx = model_store::begin_immediate(db_pool).await?;
            model_store::note_calibration_change(
                &mut tx,
                &member.body,
                calibration_lane,
                now_unix(),
            )
            .await?;
            tx.commit().await?;
            return Ok((
                RefitOutcome::Unavailable("waiting for a compatible body calibration".into()),
                Vec::new(),
            ));
        }
        body.transform = pinned.transform.clone();
        if !recipe_only && preflight_report.is_none() {
            let mut preflight_options =
                hier_options(config, &lineage, &bodies_data, None, body_pin.clone());
            preflight_options.local_firmware.insert(local_scope.clone());
            preflight_options.firmware_references = firmware_references.clone();
            preflight_options.reserved_holdouts = reserved;
            let input = HierInput {
                families: vec![FamilyData::pinned(target.clone(), snapshot.look.clone())],
                bodies: bodies_data,
            };
            validate_local_training_membership(&input.bodies[0].realizations[0])?;
            let mut eligibility = looklab_fit::eligible_local_firmware(&input, &preflight_options)?;
            // The shared rule (docs/02 §4.2) keeps the recorded reference while any contribution
            // holds it, even with no row in this training split; only then does it re-anchor.
            let previous = firmware_references.get(&member.realization);
            if !eligibility.native_capture_counts.is_empty()
                && previous.is_none_or(|reference| {
                    !eligibility.native_capture_counts.contains_key(reference)
                })
            {
                let mut tx = model_store::begin_immediate(db_pool).await?;
                if !scoped_work::lease_current(&mut tx, ownership, now_unix()).await? {
                    return Ok((RefitOutcome::Skipped, Vec::new()));
                }
                let durable = model_store::firmware_reference(&mut tx, &member.realization).await?;
                if durable.as_ref() != previous.map(|reference| &reference.version) {
                    return Ok((RefitOutcome::Skipped, Vec::new()));
                }
                let reference = bind_local_firmware_reference(
                    &mut tx,
                    &member.realization,
                    &eligibility.native_capture_counts,
                    now_unix(),
                )
                .await?;
                tx.commit().await?;
                firmware_references = reference
                    .iter()
                    .cloned()
                    .map(|reference| (member.realization.clone(), reference))
                    .collect();
                if eligibility.reference != reference {
                    preflight_options.firmware_references = firmware_references.clone();
                    eligibility = looklab_fit::eligible_local_firmware(&input, &preflight_options)?;
                }
            }
            if eligibility
                .reference
                .as_ref()
                .is_none_or(|reference| !eligibility.firmware.contains(reference))
            {
                tracing::info!(subject = %subject, firmware = ?eligibility.report.entries,
                    "conditional native firmware reference unavailable");
                ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
                return Ok((
                    RefitOutcome::Unavailable(
                        "no usable native firmware reference at this pin".into(),
                    ),
                    Vec::new(),
                ));
            }
            if eligibility.scope != local_scope {
                return Err(WorkerError::Data(
                    "local firmware eligibility names another scope".into(),
                ));
            }
            preflight_arms = eligibility.firmware;
            preflight_report = Some(eligibility.report);
            bodies_data = input.bodies;
            reserved = preflight_options.reserved_holdouts;
            let supported: BTreeSet<_> = preflight_arms
                .iter()
                .map(|firmware| firmware.version.clone())
                .collect();
            if pool.images.iter().any(|row| {
                !row.contribution
                    .firmware
                    .parse::<looklab_schema::FirmwareVersion>()
                    .is_ok_and(|version| supported.contains(&version))
            }) {
                preflight_dependencies = target_dependencies(
                    config,
                    plan,
                    std::slice::from_ref(&(member.clone(), pool.clone())),
                    &roots,
                    snapshot_version,
                    &options,
                    &partitions,
                    BodyStateStage::Native,
                    EvidenceDependencyPartition::TrainingAndReserved,
                )?;
                unrestricted = Some(pool.clone());
                pool.images.retain(|row| {
                    row.contribution
                        .firmware
                        .parse::<looklab_schema::FirmwareVersion>()
                        .is_ok_and(|version| supported.contains(&version))
                });
                crate::pool::resolve_contributors([&mut pool])?;
                continue;
            }
        } else if !recipe_only {
            // Admission can change contribution weights and usable support.
            // Never fit against caps from an arm that is no longer eligible.
            let mut check = hier_options(config, &lineage, &bodies_data, None, body_pin.clone());
            check.local_firmware.insert(local_scope.clone());
            check.firmware_references = firmware_references.clone();
            check.reserved_holdouts = reserved;
            let input = HierInput {
                families: vec![FamilyData::pinned(target.clone(), snapshot.look.clone())],
                bodies: bodies_data,
            };
            let eligibility = looklab_fit::eligible_local_firmware(&input, &check)?;
            if eligibility.firmware != preflight_arms {
                ack_subject_generation(db_pool, &subject, observed_pending, now_unix()).await?;
                return Ok((
                    RefitOutcome::Unavailable(
                        "local firmware support changed after reweighting admitted arms".into(),
                    ),
                    Vec::new(),
                ));
            }
            bodies_data = input.bodies;
            reserved = check.reserved_holdouts;
        }
        break (
            training,
            roots,
            contributors,
            prepared_modes,
            holdout_contributors,
            reserved,
            bodies_data,
            body_modes,
            control_evidence,
        );
    };
    let fallback = prior_native
        .as_ref()
        .map(|revision| native_recipe_fallback(config, revision))
        .transpose()?;
    let fingerprint = subject_fingerprint(
        &subject,
        std::slice::from_ref(&training),
        &roots,
        &target,
        &FitOptions {
            sweep_budget: 0.0,
            ..options
        },
        &partitions,
        &FitQualification::new(None, std::iter::once(member.clone())),
        &scores,
    )?;
    let fingerprint = {
        let mut digest = Sha256::new();
        digest.update(firmware_reference_fingerprint(
            &fingerprint,
            &firmware_references,
        ));
        digest.update(fit_pin_hash.as_bytes());
        digest.update(b"conditional-native-local-firmware/1");
        if let Some(report) = &preflight_report {
            serde_json::to_writer(&mut digest, report)?;
            serde_json::to_writer(&mut digest, &preflight_dependencies)?;
        }
        if let Some((hash, _)) = &local_native {
            digest.update(b"native-fit-resume");
            digest.update(hash.as_bytes());
        }
        digest.update(calibration.digest().as_bytes());
        digest.update(if recipe_only { b"recipe" } else { b"native" });
        if let Some(revision) = &prior_native {
            digest.update(revision.id.as_str().as_bytes());
        }
        db::hex(&digest.finalize())
    };
    drop(training);
    let prior_attempt = {
        let mut conn = db_pool.acquire().await?;
        model_store::fit_attempt(&mut conn, &subject).await?
    };
    let unchanged = {
        let mut conn = db_pool.acquire().await?;
        model_store::pool_fingerprint(&mut conn, &subject)
            .await?
            .as_deref()
            == Some(fingerprint.as_str())
    };
    if unchanged {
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
                .filter(|checkpoint| {
                    checkpoint
                        .input_fingerprint
                        .is_some_and(|digest| digest.to_hex() == fingerprint)
                })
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
    all.push(model_store::calibration_dependency(calibration));
    all.extend(preflight_dependencies.iter().cloned());
    if let Some(revision) = &prior_native {
        all.extend(revision.dependencies.iter().cloned());
        all.push(DependencyRef::required(
            DependencyKind::RealizationRevision,
            DependencyTarget::realization_revision(&revision.id),
        ));
        all.sort();
        all.dedup();
    }
    all.sort();
    all.dedup();
    crate::pool::complete_observation(db_pool, &mut observed, &all).await?;
    let selection_snapshot = observed.snapshot_for(&all)?;
    let mut hier_options = hier_options(config, &lineage, &bodies_data, resume, body_pin);
    hier_options.native_recipe_fallbacks.extend(fallback);
    fit_pins.apply(
        &mut hier_options,
        &target,
        &pool,
        &mut bodies_data,
        &control_evidence,
        holdout_contributors.len(),
    )?;
    hier_options.reserved_holdouts = reserved;
    for (contributor, id) in &holdout_contributors {
        if let Some(sigma) = fit_pins.log_sigma.get(contributor) {
            hier_options.pinned_sigma.insert(ContributorId(*id), *sigma);
        }
    }
    if let Some((_, report)) = &local_native {
        hier_options
            .firmware
            .extend(
                local_firmware_effective(report)
                    .into_iter()
                    .map(|(firmware, offset)| {
                        (
                            FamilyFirmwareId {
                                family: target.family.clone(),
                                realization: member.realization.clone(),
                                firmware,
                            },
                            offset,
                        )
                    }),
            );
    } else {
        hier_options.local_firmware.insert(local_scope.clone());
    }
    let input = HierInput {
        families: vec![FamilyData::pinned(target.clone(), snapshot.look.clone())],
        bodies: bodies_data,
    };
    scoped_work::bind_capture_pins(
        &mut hier_options,
        &input,
        &stored.captures,
        &stored.origin_sets,
        &stored.capture_gauges,
    );
    hier_options.firmware_references = firmware_references;
    log_fit_input(&input);
    let fit = fit_with_checkpoint(&input, &mut hier_options, fit_realizations);
    drop(input);
    let settle_terminal = async || {
        let now = now_unix();
        let mut tx = model_store::begin_immediate(db_pool).await?;
        if scoped_work::lease_current(&mut tx, ownership, now).await? {
            model_store::record_pool_fingerprint(&mut tx, &subject, &fingerprint, now).await?;
            ack_pending(&mut tx, &subject, observed_pending, now).await?;
            tx.commit().await?;
        }
        Ok::<_, WorkerError>(())
    };
    let mut fit = match fit {
        Ok(fit) => fit,
        Err(looklab_fit::FitError::NoImages) => {
            settle_terminal().await?;
            return Ok((
                RefitOutcome::Unavailable(
                    "no native images remain after partition and eligibility".to_owned(),
                ),
                Vec::new(),
            ));
        }
        Err(looklab_fit::FitError::NoModelErrorEvidence) => {
            settle_terminal().await?;
            return Ok((
                RefitOutcome::Unavailable(
                    "missing independent capture groups for held-out model error".to_owned(),
                ),
                Vec::new(),
            ));
        }
        Err(error) if crate::error::terminal_fit_error(&error) => {
            settle_terminal().await?;
            return Err(WorkerError::Fit(error));
        }
        Err(error) => return Err(error.into()),
    };
    if let Some((_, report)) = local_native {
        fit.local_firmware = vec![report];
    }
    if let Some(preflight) = preflight_report
        && let Some(report) = fit
            .local_firmware
            .iter_mut()
            .find(|report| report.scope == local_scope)
    {
        for mut entry in preflight.entries {
            if let Some(existing) = report
                .entries
                .iter_mut()
                .find(|existing| existing.firmware == entry.firmware)
            {
                existing.offered_native_images = entry.offered_native_images;
                existing.eligible_training_units = entry.eligible_training_units;
                existing.eligible_native_captures = entry.eligible_native_captures;
            } else {
                entry.offset = None;
                entry.retained_native_rows = 0;
                report.entries.push(entry);
            }
        }
        report.entries.sort_by(|a, b| a.firmware.cmp(&b.firmware));
    }
    if !recipe_only
        && fit
            .local_firmware
            .iter()
            .flat_map(|report| &report.entries)
            .any(|entry| {
                entry
                    .heldout
                    .as_ref()
                    .is_some_and(|heldout| heldout.contrast.is_some())
            })
    {
        // Direct known overlap is a positive veto; absence is not proof of the dependency closure.
        let upstream = known_local_firmware_upstream_units(
            db_pool,
            &identity,
            &target,
            &body_state,
            calibration,
            &hier_options.reserved_holdouts,
        )
        .await?;
        for heldout in fit
            .local_firmware
            .iter_mut()
            .flat_map(|report| &mut report.entries)
            .filter_map(|entry| entry.heldout.as_mut())
        {
            heldout.mark_upstream_overlap(&upstream);
        }
    }
    let digest =
        Sha256Hex::parse(&fingerprint).map_err(|error| WorkerError::Data(error.to_string()))?;
    let effective: BTreeSet<_> = fit
        .local_firmware
        .iter()
        .find(|report| report.scope == local_scope)
        .map(local_firmware_effective)
        .unwrap_or_default()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    let native_ready = !recipe_only && fit.native_publishable() && !effective.is_empty();
    let defer_recipe = native_ready
        && effective != preflight_arms
        && pool.images.iter().any(|row| {
            row.role == EvidenceRole::Recipe
                && row.is_eligible()
                && row
                    .contribution
                    .firmware
                    .parse::<looklab_schema::FirmwareVersion>()
                    .is_ok_and(|version| effective.iter().any(|id| id.version == version))
        });
    let recipe_ready = !effective.is_empty()
        && !defer_recipe
        && (recipe_only || (native_ready && effective == preflight_arms))
        && fit.recipe_publishable();
    let native_waiting = fit.diagnostics.native_not_fitted;
    let recipe_waiting = fit.realizations.iter().find_map(|parameters| {
        let evidence = &control_evidence[&parameters.id];
        (evidence.fit_rows.len() > evidence.native_fit_rows.len())
            .then_some(parameters.not_fitted)
            .flatten()
    });
    let publishable =
        fit.numerically_publishable() || native_ready || (recipe_ready && native_waiting.is_some());
    let writes = match (native_ready, recipe_ready) {
        (true, true) => Some(RealizationWrites::Both),
        (true, false) => Some(RealizationWrites::Native),
        (false, true) => Some(RealizationWrites::Recipe),
        (false, false) => None,
    };
    let waiting = if recipe_only {
        recipe_waiting.or(fit.diagnostics.not_fitted)
    } else {
        fit.diagnostics.not_fitted
    };
    if writes.is_none() && (waiting.is_some() || publishable) {
        let now = now_unix();
        let mut tx = model_store::begin_immediate(db_pool).await?;
        if scoped_work::conditional_calibration(&mut tx, &target, &member.body).await?
            != Some(calibration)
            || model_store::family_head(&mut tx, &plan.family_id)
                .await?
                .is_none_or(|head| head.target != target)
            || !model_store::execution_current(
                &mut tx,
                lease(ownership, &ownership.server_id()),
                &source_identity::sources().storage(),
                &all,
                &selection_snapshot,
            )
            .await?
        {
            return Ok((RefitOutcome::Skipped, Vec::new()));
        }
        record_conditional_eligibility(&mut tx, digest, &control_evidence, &fit, true, now).await?;
        model_store::clear_fit_attempt(&mut tx, &subject).await?;
        model_store::resolve_fit_hold(&mut tx, &subject).await?;
        model_store::record_pool_fingerprint(&mut tx, &subject, &fingerprint, now).await?;
        ack_pending(&mut tx, &subject, observed_pending, now).await?;
        tx.commit().await?;
        return Ok((
            waiting.map_or(
                RefitOutcome::Held(target.version.get()),
                RefitOutcome::NotFitted,
            ),
            Vec::new(),
        ));
    }
    let native_noise = contributor_noise(&contributors, &fit.profiled_sigma);
    let published_noise = fit
        .published_profiled_sigma
        .as_ref()
        .map(|sigma| contributor_noise(&contributors, sigma));
    hier_options.resume = None;
    let now = now_unix();
    log_fit_result(&fit.diagnostics, publishable);
    if !publishable || writes.is_none() {
        let state = serde_json::to_string(&StoredCheckpoint {
            state: fit.state.clone(),
            inventories: body_modes.clone(),
            input_fingerprint: Some(digest),
        })?;
        let mut conn = model_store::begin_immediate(db_pool).await?;
        if !scoped_work::lease_current(&mut conn, ownership, now).await? {
            return Ok((RefitOutcome::Skipped, Vec::new()));
        }
        record_conditional_eligibility(&mut conn, digest, &control_evidence, &fit, false, now)
            .await?;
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
        model_store::record_pool_fingerprint(&mut conn, &subject, &fingerprint, now).await?;
        ack_pending(&mut conn, &subject, observed_pending, now).await?;
        conn.commit().await?;
        return Ok((RefitOutcome::NotConverged(target.version.get()), Vec::new()));
    }
    {
        let mut conn = db_pool.acquire().await?;
        model_store::clear_fit_attempt(&mut conn, &subject).await?;
        model_store::resolve_fit_hold(&mut conn, &subject).await?;
    }
    let selection_dependencies = all;
    let mut target_deps = target_dependencies(
        config,
        plan,
        std::slice::from_ref(&(member.clone(), pool.clone())),
        &roots,
        snapshot_version,
        &options,
        &partitions,
        BodyStateStage::Native,
        EvidenceDependencyPartition::TrainingAndReserved,
    )?;
    target_deps.push(model_store::calibration_dependency(calibration));
    target_deps.extend(preflight_dependencies);
    if recipe_only && let Some(revision) = &prior_native {
        target_deps.extend(revision.dependencies.iter().cloned());
        target_deps.push(DependencyRef::required(
            DependencyKind::RealizationRevision,
            DependencyTarget::realization_revision(&revision.id),
        ));
        target_deps.sort();
        target_deps.dedup();
    }
    target_deps.sort();
    target_deps.dedup();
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
    let body_versions = BTreeMap::from([(
        member.body.clone(),
        PersistedBody {
            native: Some(body_state.version),
            published: body_state.version,
            gauge: body_state.pins.gauge.sha256,
            transform_version: pool.transforms.version(),
        },
    )]);
    let diagnostic = if native_waiting.is_some() {
        None
    } else {
        prepare_diagnostic(
            db_pool,
            config,
            plan,
            &target,
            member,
            snapshot_version,
            pool.transforms.version(),
            None,
            now,
        )
        .await?
    };
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if model_store::firmware_reference(&mut tx, &member.realization)
        .await?
        .as_ref()
        != fit
            .local_firmware
            .iter()
            .find(|report| {
                report.scope.realization == member.realization && report.scope.target == target
            })
            .and_then(|report| report.reference.as_ref())
            .map(|reference| &reference.version)
        || scoped_work::conditional_calibration(&mut tx, &target, &member.body).await?
            != Some(calibration)
        || model_store::family_head(&mut tx, &plan.family_id)
            .await?
            .is_none_or(|head| head.target != target)
        || !model_store::execution_current(
            &mut tx,
            lease(ownership, &ownership.server_id()),
            &source_identity::sources().storage(),
            &selection_dependencies,
            &selection_snapshot,
        )
        .await?
    {
        return Ok((RefitOutcome::Skipped, Vec::new()));
    }
    record_conditional_eligibility(&mut tx, digest, &control_evidence, &fit, true, now).await?;
    let partition = &partitions[&(member.body.clone(), member.realization.clone())];
    let membership = if let Some(unrestricted) = &unrestricted {
        let admitted_groups = pool
            .images
            .iter()
            .map(evidence_group)
            .collect::<Result<BTreeSet<_>>>()?;
        let admitted_partition = Partition {
            assessment: partition
                .assessment
                .intersection(&admitted_groups)
                .cloned()
                .collect(),
            training_groups: partition
                .training_groups
                .intersection(&admitted_groups)
                .cloned()
                .collect(),
            holdout: BTreeMap::new(),
        };
        membership(unrestricted, &admitted_partition)?
    } else {
        membership(&pool, partition)?
    };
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
        writes.expect("a publishable fit has a certified stage"),
        Some((
            &native_noise,
            published_noise.as_ref().unwrap_or(&native_noise),
        )),
        safety,
        now,
    )
    .await?;
    if defer_recipe && native_version.is_some() {
        model_store::note_fit_evidence(&mut tx, &member.realization, None, now).await?;
    }
    for (scope, version) in [
        (looklab_schema::PinnedFitScope::Realization, native_version),
        (looklab_schema::PinnedFitScope::Recipe, recipe_version),
    ] {
        if let Some(version) = version {
            let revision =
                RealizationRevisionId::for_version(&looklab_schema::BodyRealizationVersionId {
                    realization: member.realization.clone(),
                    target: target.clone(),
                    version,
                });
            model_store::record_pinned_fit_publication(&mut tx, &subject, scope, digest, &revision)
                .await?;
        }
    }
    let mut touched = Vec::new();
    let mut candidates: Vec<(ModelSubject, ModelVersionId)> = Vec::new();
    if native_version.or(recipe_version).is_some()
        && let Some(published) = body_versions.get(&member.body)
    {
        touched.push(TouchedEpoch {
            body: member.body.clone(),
            epoch: member.realization.epoch.get(),
            snapshot_version,
            snapshot_root: snapshot_root.to_owned(),
            published_state_version: published.published,
        });
    }
    if let Some(version) = recipe_version {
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
            select_experimental(
                db_pool,
                ownership,
                &subject.key(),
                candidate,
                &target,
                observed_pending,
                observed_anchor,
                now,
            )
            .await?;
        }
    }
    if native_waiting.is_none()
        && let Ok(projection_weighted) = weights::weigh_family(
            std::slice::from_ref(&projection_pool),
            &params,
            &roots.weights,
            &scores,
        )
    {
        let projection_contributors =
            weights::family_contributor_index(std::slice::from_ref(&projection_pool), &scores);
        let state_bodies = &fit.state.bodies;
        let state_realizations = &fit.state.realizations;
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
    } else if native_waiting.is_none() {
        tracing::warn!(family = %plan.family, "firmware split weighting failed");
    }
    {
        let mut conn = db_pool.acquire().await?;
        ack_pending(&mut conn, &subject, observed_pending, now).await?;
    }
    Ok((
        recipe_version
            .or(native_version)
            .map_or(RefitOutcome::Held(target.version.get()), |version| {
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
        holdout: BTreeMap::new(),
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
        charts: pool.charts.clone(),
        snapshot_version: pool.snapshot_version,
        data: pool.data.clone(),
        observation: pool.observation.clone(),
        consistency_snapshot: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn reserved_holdouts(
    members: &[(ScopeMember, LookPool)],
    partitions: &BTreeMap<(UploadBodyId, BodyRealizationId), Partition>,
    identity: &crate::pool::HoldoutIdentity,
    modes: &BTreeMap<UploadBodyId, BodyModes>,
    params: &TrustParams,
    roots: &crate::roots::RootWeights,
    scores: &ConsistencyScores,
    contributors: &mut std::collections::HashMap<looklab_trust::EffectiveContributorId, u32>,
) -> Result<Vec<ReservedRealization>> {
    let mut pools = Vec::with_capacity(members.len());
    for (member, pool) in members {
        let partition = &partitions[&(member.body.clone(), member.realization.clone())];
        let mut reserved = pool.clone();
        reserved.images.clear();
        for image in &pool.images {
            if image.role == EvidenceRole::Native
                && image.is_eligible()
                && partition.assessment.contains(&evidence_group(image)?)
                && identity.unit(image)?.is_reserved()
            {
                reserved.images.push(image.clone());
            }
        }
        pools.push(reserved);
    }
    let held_contributors: BTreeSet<_> = weights::family_contributor_index(&pools, scores)
        .into_keys()
        .collect();
    for contributor in held_contributors {
        let id = u32::try_from(contributors.len())
            .map_err(|_| WorkerError::Data("too many holdout contributors".into()))?;
        contributors.entry(contributor).or_insert(id);
    }
    let weighted = weights::weigh_family(&pools, params, roots, scores)?;
    let mut result = Vec::new();
    for ((member, _), pool) in members.iter().zip(&pools) {
        let epoch = realization_epoch(&pool.resources.schema, &member.realization)?;
        let Some(body_modes) = modes.get(&member.body) else {
            continue;
        };
        let units = pool
            .images
            .iter()
            .map(|image| {
                Ok(looklab_fit::HoldoutGroupId::new(
                    identity.unit(image)?.key(),
                ))
            })
            .collect::<Result<_>>()?;
        let mut images = Vec::new();
        for (index, _) in weighted.body_entries_native(pool) {
            let image = &pool.images[index];
            let Some((exposure, wb_mode)) = fit_calibration_modes(epoch, image, body_modes) else {
                continue;
            };
            let mut fit = weights::stage_fit_image(pool, &weighted, contributors, index);
            fit.exposure_mode = exposure;
            fit.holdout_group = Some(looklab_fit::HoldoutGroupId::new(
                identity.unit(image)?.key(),
            ));
            images.push(HierImage {
                image: fit,
                firmware: FirmwareId::new(
                    member.body.clone(),
                    ControlEpochId::new(member.realization.epoch.get()),
                    &image.contribution.firmware,
                )?,
                wb_mode,
            });
        }
        result.push(ReservedRealization {
            realization: member.realization.clone(),
            units,
            images,
        });
    }
    Ok(result)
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
        } else if partition.training_groups.contains(&group) {
            StoredEvidenceRole::Training
        } else {
            StoredEvidenceRole::Excluded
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

fn body_modes_for_pools<'a>(
    pools: impl IntoIterator<Item = &'a LookPool>,
) -> Result<BTreeMap<UploadBodyId, BodyModes>> {
    let mut by_body: BTreeMap<_, (Vec<_>, BTreeSet<_>)> = BTreeMap::new();
    for pool in pools {
        let (epochs, physical) = by_body.entry(&pool.body).or_default();
        epochs.push(realization_epoch(
            &pool.resources.schema,
            &pool.realization,
        )?);
        physical.extend(physical_wb_modes(pool));
    }
    Ok(by_body
        .into_iter()
        .map(|(body, (epochs, physical))| (body.clone(), mode_maps(&epochs, &physical)))
        .collect())
}

fn realization_epoch<'a>(
    schema: &'a looklab_schema::ControlSchema,
    realization: &BodyRealizationId,
) -> Result<&'a Epoch> {
    schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == realization.epoch.get())
        .ok_or_else(|| {
            WorkerError::Data(format!(
                "epoch {} is not in the schema of {}",
                realization.epoch.get(),
                realization.body
            ))
        })
}

fn fit_calibration_modes(
    epoch: &Epoch,
    image: &PoolImage,
    modes: &BodyModes,
) -> Option<(ExposureModeId, WbModeClass)> {
    let exposure_key = &epoch
        .exposure_modes
        .get(image.exposure_mode.0 as usize)?
        .key;
    let exposure = modes
        .exposure
        .iter()
        .find_map(|(id, key)| (key == exposure_key).then_some(*id))?;
    let wb = wb_class(
        epoch,
        &image.settings,
        modes,
        image.physical.as_ref().map(|physical| &physical.wb_mode),
    )?;
    Some((exposure, wb))
}

fn admit_calibration_pools(
    members: &mut [(ScopeMember, LookPool)],
) -> Result<BTreeMap<UploadBodyId, BodyModes>> {
    let modes = body_modes_for_pools(members.iter().map(|(_, pool)| pool))?;
    let mut changed = false;
    for (member, pool) in members.iter_mut() {
        let epoch = realization_epoch(&pool.resources.schema, &member.realization)?;
        let before = pool.images.len();
        pool.images
            .retain(|image| fit_calibration_modes(epoch, image, &modes[&member.body]).is_some());
        changed |= pool.images.len() != before;
    }
    crate::pool::resolve_contributors(members.iter_mut().map(|(_, pool)| pool))?;
    if changed {
        body_modes_for_pools(members.iter().map(|(_, pool)| pool))
    } else {
        Ok(modes)
    }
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
            let epoch = realization_epoch(&pool.resources.schema, &member.realization)?;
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
            for image in &pool.images {
                if let Some(weight) = weighted.get(&image.image.id) {
                    evidence.native_pooled_cap |= weight.native_pooled_cap;
                    evidence.published_pooled_cap |= weight.published_pooled_cap;
                }
            }
            let held_out = pool
                .images
                .iter()
                .filter(|image| {
                    evidence_group(image)
                        .is_ok_and(|group| !partition.training_groups.contains(&group))
                })
                .count();
            for index in &entries {
                let image = &pool.images[*index];
                if !partition.training_groups.contains(&evidence_group(image)?) {
                    continue;
                }
                let (exposure, wb_mode) = fit_calibration_modes(epoch, image, &modes)
                    .expect("weighted rows passed calibration admission");
                let mut fit = weights::stage_fit_image(pool, weighted, contributors, *index);
                fit.holdout_group = partition
                    .holdout
                    .get(&image.image.id)
                    .map(|unit| looklab_fit::HoldoutGroupId::new(unit.key()));
                fit.exposure_mode = exposure;
                if fit.intent == ImageIntent::Native {
                    evidence.native_fit_rows.insert(image.image.id);
                    *wb_counts.entry(wb_mode).or_default() += 1;
                    if let Some(id) = fit.capture_id {
                        evidence.native_captures.insert(id);
                    }
                }
                let look_weights = fit.stage_weights.look();
                if crate::pool::is_control_evidence(pool, image)? {
                    match image.role {
                        EvidenceRole::Native => evidence.native.insert(image.image.id),
                        EvidenceRole::Recipe => evidence.recipe.insert(image.image.id),
                    };
                }
                evidence.fit_rows.push(image.image.id);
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
                Some(zero)
            };
            control.insert(member.realization.clone(), evidence);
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
    let epoch = schema.epochs.last();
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

#[cfg(feature = "fit-replay")]
fn body_pin_from_params(params: &MatchParams, modes: &mut BodyModes) -> Option<BodyWarmStart> {
    let delta = looklab_body::Delta6::new(params.transform.delta).ok()?;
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

async fn bind_firmware_references<'a>(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    options: &mut HierOptions,
    input: &HierInput,
    pools: impl IntoIterator<Item = (&'a FamilyPlan, &'a ScopeMember, &'a LookPool)>,
) -> Result<()> {
    options.firmware_references =
        resolve_firmware_references(db_pool, config, &input.bodies, pools).await?;
    Ok(())
}

async fn resolve_firmware_references<'a>(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    bodies: &[BodyData],
    pools: impl IntoIterator<Item = (&'a FamilyPlan, &'a ScopeMember, &'a LookPool)>,
) -> Result<BTreeMap<BodyRealizationId, FirmwareId>> {
    let subjects: BTreeSet<_> = bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .map(|realization| &realization.id)
        .collect();
    let mut counts = BTreeMap::new();
    for (plan, member, pool) in pools {
        if !subjects.contains(&member.realization) {
            continue;
        }
        let unrestricted;
        let pool = if matches!(member.scope, EvidenceScope::Qualified { .. }) {
            unrestricted = crate::pool::build(
                db_pool,
                config,
                &member.body,
                &pool.look,
                &member.realization,
                &EvidenceScope::Experimental,
            )
            .await?;
            &unrestricted
        } else {
            pool
        };
        let versions = counts
            .entry(member.realization.clone())
            .or_insert_with(|| (plan, BTreeMap::new()));
        native_capture_ids(member, pool, &mut versions.1)?;
    }
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let mut references = BTreeMap::new();
    for (realization, (plan, versions)) in counts {
        let captures = versions
            .into_iter()
            .map(|(version, ids)| (version, ids.len()))
            .collect();
        if let Some(version) = scoped_work::bind_firmware_reference_and_queue(
            &mut tx,
            plan,
            &realization,
            &captures,
            now_unix(),
        )
        .await?
        {
            references.insert(
                realization.clone(),
                FirmwareId {
                    body: realization.body,
                    epoch: realization.epoch,
                    version,
                },
            );
        }
    }
    tx.commit().await?;
    Ok(references)
}

/// Distinct eligible native captures per firmware version, the reference rule's count.
fn native_capture_ids(
    member: &ScopeMember,
    pool: &LookPool,
    versions: &mut BTreeMap<looklab_schema::FirmwareVersion, BTreeSet<looklab_fit::CaptureId>>,
) -> Result<()> {
    for image in pool
        .images
        .iter()
        .filter(|image| image.is_eligible() && image.role == EvidenceRole::Native)
    {
        let firmware = FirmwareId::new(
            member.body.clone(),
            member.realization.epoch,
            &image.contribution.firmware,
        )?;
        versions
            .entry(firmware.version)
            .or_default()
            .insert(image.capture_id());
    }
    Ok(())
}

/// A moderator's firmware re-anchor (docs/02 §4.2): in one transaction the documented rule
/// chooses among the subject's other versions from their eligible native captures, the history
/// and audit rows are written, and the subject's family update and realization fit are queued.
/// `actor` is the moderator's internal id or `cli`.
///
/// # Errors
/// An unknown subject, a subject without a reference, or no other version with eligible native
/// captures.
pub async fn moderator_reanchor_firmware(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    realization: &BodyRealizationId,
    actor: &str,
    reason: &str,
) -> Result<looklab_schema::FirmwareVersion> {
    let body = UploadBodyId::new(realization.body.as_str())
        .map_err(|error| WorkerError::Data(error.to_string()))?;
    let plans = discover_plans(db_pool, config, std::slice::from_ref(&body)).await?;
    let (plan, member) = plans
        .iter()
        .find_map(|plan| {
            plan.members
                .iter()
                .chain(&plan.nonmembers)
                .find(|member| member.realization == *realization)
                .map(|member| (plan, member))
        })
        .ok_or_else(|| WorkerError::Data(format!("no fitted subject {realization:?}")))?;
    let pool = crate::pool::build(
        db_pool,
        config,
        &member.body,
        &plan.family,
        &member.realization,
        &EvidenceScope::Experimental,
    )
    .await?;
    let mut versions = BTreeMap::new();
    native_capture_ids(member, &pool, &mut versions)?;
    let captures = versions
        .into_iter()
        .map(|(version, ids)| (version, ids.len()))
        .collect();
    let now = now_unix();
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let reference = model_store::moderator_reanchor_firmware_reference(
        &mut tx,
        realization,
        &captures,
        actor,
        reason,
        now,
    )
    .await?;
    scoped_work::queue_firmware_family_update(&mut tx, plan, now).await?;
    model_store::note_evidence_arrival(&mut tx, &SubjectKey::for_realization(realization), now)
        .await?;
    tx.commit().await?;
    Ok(reference)
}

fn firmware_reference_fingerprint<'a>(
    fingerprint: &str,
    references: impl IntoIterator<Item = (&'a BodyRealizationId, &'a FirmwareId)>,
) -> String {
    let mut digest = Sha256::new();
    digest.update(fingerprint.as_bytes());
    for (subject, firmware) in references {
        digest.update(SubjectKey::for_realization(subject).as_str().as_bytes());
        digest.update([0]);
        digest.update(firmware.version.as_str().as_bytes());
        digest.update([0]);
    }
    db::hex(&digest.finalize())
}

/// The latest gauge designation naming one of `bodies` ([docs/02 §2.1]).
///
/// [docs/02 §2.1]: ../../../docs/02-color-pipeline.md
async fn component_designation<'a>(
    db_pool: &SqlitePool,
    bodies: impl IntoIterator<Item = &'a UploadBodyId>,
) -> Result<Option<admin::GaugeDesignation>> {
    let mut conn = db_pool.acquire().await?;
    component_designation_conn(&mut conn, bodies).await
}

async fn component_designation_conn<'a>(
    conn: &mut sqlx::SqliteConnection,
    bodies: impl IntoIterator<Item = &'a UploadBodyId>,
) -> Result<Option<admin::GaugeDesignation>> {
    let bodies: BTreeSet<&UploadBodyId> = bodies.into_iter().collect();
    Ok(admin::gauge_designations(conn)
        .await?
        .into_iter()
        .rev()
        .find(|designation| bodies.contains(&designation.reference.body)))
}

/// A published native fit consumes the approval, even if later reverted.
async fn reanchor_pending(
    db_pool: &SqlitePool,
    designation: Option<&admin::GaugeDesignation>,
    history: &[admin::GaugeDesignation],
    family: &LookSlug,
    previous: Option<&TargetSnapshot>,
) -> Result<bool> {
    let (Some(current), Some(previous)) = (designation, previous) else {
        return Ok(false);
    };
    let mut approval = current;
    let includes = |designation: &admin::GaugeDesignation| {
        designation
            .families
            .as_ref()
            .is_none_or(|families| families.contains(family))
    };
    if !includes(approval) {
        return Ok(false);
    }
    while let Some(parent) = approval
        .supersedes
        .and_then(|id| history.iter().find(|entry| entry.id == id))
    {
        if !includes(parent) {
            break;
        }
        approval = parent;
    }
    // A family's initial publication establishes its anchor without a re-anchor audit.
    if previous
        .record
        .gauge_designation
        .as_ref()
        .is_some_and(|used| used.reanchor.is_none() && used.designation >= approval.id)
    {
        return Ok(false);
    }
    let consumed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log
         WHERE type = 're_anchor' AND json_extract(payload, '$.look') = ?
           AND json_extract(payload, '$.gauge_designation') BETWEEN ? AND ?)",
    )
    .bind(family.as_str())
    .bind(approval.id.get())
    .bind(current.id.get())
    .fetch_one(db_pool)
    .await?;
    Ok(!consumed)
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

/// The checkpoint an unconverged component fit recorded for every one of its families.
#[cfg(test)]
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

pub(crate) type DecodedFirmware = (
    Vec<(FirmwareId, [f64; 2])>,
    Option<looklab_schema::FirmwareBinding>,
);

pub(crate) fn decode_fit_firmware(
    bytes: &[u8],
    realization: &BodyRealizationId,
    target: &FamilyTargetId,
) -> serde_json::Result<DecodedFirmware> {
    let state = serde_json::from_slice::<PinnedFirmware>(bytes)?.state;
    if let Some(report) = &state.local_firmware {
        if report.scope.realization != *realization
            || report.scope.target != *target
            || state.firmware_reference != report.reference
        {
            return Err(serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "local firmware scope mismatch",
            )));
        }
        return Ok((
            local_firmware_effective(report),
            Some(local_firmware_binding(report)),
        ));
    }
    let mut firmware: Vec<_> = state
        .firmware
        .into_iter()
        .filter(|(id, _)| {
            id.family == target.family
                && id
                    .realization
                    .as_ref()
                    .is_none_or(|owner| owner == realization)
                && id.firmware.body == realization.body
                && id.firmware.epoch == realization.epoch
                && state.firmware_reference.as_ref() != Some(&id.firmware)
        })
        .map(|(id, shift)| (id.firmware, shift))
        .collect();
    if let Some(reference) = state.firmware_reference {
        firmware.push((reference, [0.0; 2]));
    }
    firmware.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    Ok((firmware, None))
}

fn local_firmware_binding(
    report: &looklab_fit::LocalFirmwareReport,
) -> looklab_schema::FirmwareBinding {
    looklab_schema::FirmwareBinding {
        owner: looklab_schema::FirmwareOwner::ConditionalRealization,
        reference: report.reference.as_ref().map(schema_firmware_id),
    }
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

async fn apply_consistency_scores(
    db_pool: &SqlitePool,
    members: &mut [(ScopeMember, LookPool)],
) -> Result<ConsistencyScores> {
    let scores = load_consistency_scores(db_pool, members).await?;
    for (_, pool) in members {
        pool.images.retain(|image| !scores.excludes(image));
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
    if let Some(context) = &report.context {
        use looklab_trust::RootComparisonStatus;
        match context.status {
            RootComparisonStatus::NoAdmittedRoots => {
                return format!("root vs {label}: not applicable (no admitted roots)");
            }
            RootComparisonStatus::NoReference => {
                return format!("root vs {label}: not applicable (no reference version)");
            }
            RootComparisonStatus::Insufficient => {
                return format!(
                    "root vs {label}: insufficient ({} of {} cases comparable)",
                    context.comparable_cases, context.cases
                );
            }
            RootComparisonStatus::Pass | RootComparisonStatus::Fail => {}
        }
    }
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
    calibration: Option<looklab_schema::CalibrationVersionId>,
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
    let retained_calibration = if let Some(id) = calibration {
        if !model_store::bind_family_calibration(conn, target, id, now).await? {
            return Err(WorkerError::Data(
                "family update calibration was superseded".to_owned(),
            ));
        }
        model_store::calibration_pin_health(conn, id).await?
            != model_store::CalibrationPinHealth::Current
    } else {
        false
    };

    let expected_anchor = observed_anchor;
    let seed_bodies: Vec<UploadBodyId> = plan
        .members
        .iter()
        .map(|member| member.body.clone())
        .collect();
    let source_limited = retained_calibration
        || plan.kind != PlanKind::Qualified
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
        stale => {
            return Err(WorkerError::Data(format!(
                "family candidate was fenced: {stale:?}"
            )));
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
    fn local_firmware(
        &self,
        _scope: &looklab_fit::LocalFirmwareScope,
    ) -> Option<&looklab_fit::LocalFirmwareReport> {
        None
    }
    fn family_firmware(
        &self,
        target: &FamilyTargetId,
        realization: &BodyRealizationId,
    ) -> Vec<(FirmwareId, [f64; 2])> {
        self.firmware()
            .iter()
            .filter(|(key, _)| key.family == target.family && &key.realization == realization)
            .map(|(key, offset)| (key.firmware.clone(), *offset))
            .collect()
    }
    /// The realization's typed firmware arms (docs/02 §4.2); `None` publishes the legacy table.
    fn firmware_arms(
        &self,
        _target: &FamilyTargetId,
        _realization: &BodyRealizationId,
    ) -> Option<Vec<(FirmwareId, looklab_fit::hierarchical::FirmwareArm)>> {
        None
    }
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
    firmware_reference: Option<FirmwareId>,
    clip_k: f64,
    model: Option<ControlResponseModel>,
    response_covariance: Option<looklab_model::file::ResponseCovarianceEstimate>,
    recipe_fitted: bool,
    native_not_fitted: Option<looklab_schema::NotFittedReason>,
    native_sample_counts: looklab_schema::FitSampleCounts,
    sample_counts: looklab_schema::FitSampleCounts,
    images: Vec<ImageNuisances>,
    captures: Vec<looklab_fit::RealizationCaptureNuisance>,
}

impl FitOutput for looklab_fit::hierarchical::HierarchicalFit {
    const ESTIMATOR: RealizationEstimator = RealizationEstimator::FamilyUpdate;

    fn bodies(&self) -> &[BodyParameters] {
        &self.bodies
    }

    fn firmware(&self) -> &[(FamilyFirmwareId, [f64; 2])] {
        &self.state.firmware
    }

    fn firmware_arms(
        &self,
        target: &FamilyTargetId,
        realization: &BodyRealizationId,
    ) -> Option<Vec<(FirmwareId, looklab_fit::hierarchical::FirmwareArm)>> {
        let arms: Vec<_> = self
            .firmware_arms
            .iter()
            .filter(|(key, _)| key.family == target.family && &key.realization == realization)
            .map(|(key, arm)| (key.firmware.clone(), arm.clone()))
            .collect();
        (!arms.is_empty()).then_some(arms)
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
                firmware_reference: realization.firmware_reference.clone(),
                clip_k: realization.clip_k,
                model: realization.model.clone(),
                response_covariance: realization.response_covariance.clone(),
                recipe_fitted: realization.recipe_fitted,
                native_not_fitted: realization.native_not_fitted,
                native_sample_counts: realization.native_sample_counts,
                sample_counts: realization.sample_counts,
                images: realization.images.clone(),
                captures: realization.captures.clone(),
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
    fn local_firmware(
        &self,
        scope: &looklab_fit::LocalFirmwareScope,
    ) -> Option<&looklab_fit::LocalFirmwareReport> {
        self.local_firmware
            .iter()
            .find(|report| &report.scope == scope)
    }

    fn firmware_arms(
        &self,
        target: &FamilyTargetId,
        realization: &BodyRealizationId,
    ) -> Option<Vec<(FirmwareId, looklab_fit::hierarchical::FirmwareArm)>> {
        self.local_firmware(&looklab_fit::LocalFirmwareScope {
            target: target.clone(),
            realization: realization.clone(),
        })
        .and_then(looklab_fit::LocalFirmwareReport::arms)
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
                firmware_reference: realization.firmware_reference.clone(),
                clip_k: realization.clip_k,
                model: realization.model.clone(),
                response_covariance: realization.response_covariance.clone(),
                recipe_fitted: realization.recipe_fitted,
                native_not_fitted: realization.native_not_fitted,
                native_sample_counts: realization.native_sample_counts,
                sample_counts: realization.sample_counts,
                images: realization.images.clone(),
                captures: realization.captures.clone(),
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RealizationWrites {
    Native,
    Recipe,
    Both,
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
    writes: RealizationWrites,
    profiled_sigma: Option<(&ContributorNoise, &ContributorNoise)>,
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
    let native_covariance = native_crm.as_ref().map(|crm| {
        response_covariance_artifact(
            crm,
            if realization.recipe_fitted {
                None
            } else {
                realization.response_covariance.as_ref()
            },
        )
    });
    let published_covariance = published_crm
        .as_ref()
        .map(|crm| response_covariance_artifact(crm, realization.response_covariance.as_ref()));
    let local_firmware = fit.local_firmware(&looklab_fit::LocalFirmwareScope {
        target: target.clone(),
        realization: member.realization.clone(),
    });
    let family_firmware = local_firmware.map_or_else(
        || fit.family_firmware(target, &member.realization),
        local_firmware_effective,
    );
    let firmware_arms = fit.firmware_arms(target, &member.realization);
    let local_state_firmware = local_firmware.map(|_| {
        family_firmware
            .iter()
            .map(|(firmware, offset)| {
                (
                    FamilyFirmwareId {
                        family: target.family.clone(),
                        realization: member.realization.clone(),
                        firmware: firmware.clone(),
                    },
                    *offset,
                )
            })
            .collect::<Vec<_>>()
    });
    let stored_firmware = local_state_firmware
        .as_deref()
        .unwrap_or_else(|| fit.firmware());
    let empty_noise = BTreeMap::new();
    let (native_sigma, published_sigma) = profiled_sigma.unwrap_or((&empty_noise, &empty_noise));
    let mut native_edges = dependencies.to_vec();
    native_edges.extend(native_stage.iter().cloned());
    native_edges.sort();
    native_edges.dedup();
    let mut published_edges = dependencies.to_vec();
    published_edges.extend(published_stage.iter().cloned());
    published_edges.sort();
    published_edges.dedup();
    let native_version = if writes != RealizationWrites::Recipe {
        let native_captures: Vec<_> = realization
            .captures
            .iter()
            .filter(|capture| control.native_captures.contains(&capture.id))
            .copied()
            .collect();
        Some(
            persist_one_revision(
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
                native_covariance.as_ref(),
                native_provenance.as_ref(),
                StoredFitState {
                    firmware: stored_firmware,
                    firmware_reference: local_firmware
                        .map_or(realization.firmware_reference.as_ref(), |report| {
                            report.reference.as_ref()
                        }),
                    local_firmware,
                    profiled_log_sigma: native_sigma,
                    fit_rows: &control.fit_rows,
                    response_coefficients: &native_warm.coefficients,
                    pooled_cap: control.native_pooled_cap,
                    recipe_local_modes: None,
                    capture_nuisances: &native_captures,
                    native_not_fitted: None,
                },
                membership,
                &native_edges,
                native_warm.clip_k,
                &family_firmware,
                firmware_arms.as_deref(),
                realization.native_sample_counts,
                now,
            )
            .await?,
        )
    } else {
        None
    };
    if writes == RealizationWrites::Native || !realization.recipe_fitted {
        return Ok((native_version, None));
    }
    if local_firmware.is_some()
        && let Some(version) = native_version
    {
        let revision =
            RealizationRevisionId::for_version(&looklab_schema::BodyRealizationVersionId {
                realization: member.realization.clone(),
                target: target.clone(),
                version,
            });
        published_edges.push(DependencyRef::required(
            DependencyKind::RealizationRevision,
            DependencyTarget::realization_revision(&revision),
        ));
        published_edges.sort();
        published_edges.dedup();
    }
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
        published_covariance.as_ref(),
        published_provenance.as_ref(),
        StoredFitState {
            firmware: stored_firmware,
            firmware_reference: local_firmware
                .map_or(realization.firmware_reference.as_ref(), |report| {
                    report.reference.as_ref()
                }),
            local_firmware,
            profiled_log_sigma: published_sigma,
            fit_rows: &control.fit_rows,
            response_coefficients: &published_warm.coefficients,
            pooled_cap: control.published_pooled_cap,
            recipe_local_modes: None,
            capture_nuisances: &realization.captures,
            native_not_fitted: realization.native_not_fitted,
        },
        membership,
        &published_edges,
        realization.clip_k,
        &family_firmware,
        firmware_arms.as_deref(),
        realization.sample_counts,
        now,
    )
    .await?;
    Ok((native_version, Some(recipe_version)))
}
fn response_covariance_artifact(
    crm: &ControlResponseModel,
    estimate: Option<&looklab_model::file::ResponseCovarianceEstimate>,
) -> looklab_match::ControlCovariance {
    use looklab_model::file::{
        CalibrationCovarianceState, MissingResponseCovariance, ProbeUncertaintyMethod,
        ResponseCovarianceAbsence,
    };
    let parameter_ids = crm.parameter_ids();
    let (covariance, missing) = match estimate {
        Some(estimate) => (estimate.matrix.clone(), estimate.missing.clone()),
        None => (
            vec![0.0; parameter_ids.len().pow(2)],
            parameter_ids
                .iter()
                .cloned()
                .map(|parameter| MissingResponseCovariance {
                    parameter,
                    reason: ResponseCovarianceAbsence::NotComputed,
                })
                .collect(),
        ),
    };
    looklab_match::ControlCovariance {
        parameter_ids,
        covariance,
        missing,
        uncertainty_method: ProbeUncertaintyMethod::Joint,
        calibration_covariance: CalibrationCovarianceState::Absent,
        band_factor: estimate.map_or_else(Default::default, |estimate| estimate.band_factor),
        band_covariance: estimate.and_then(|estimate| estimate.band_matrix.clone()),
    }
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
    covariance: Option<&looklab_match::ControlCovariance>,
    control_response: Option<&ControlResponseProvenance>,
    state: StoredFitState<'_>,
    membership: &EvidenceMembership,
    dependencies: &[DependencyRef],
    clip_k: f64,
    family_firmware: &[(FirmwareId, [f64; 2])],
    firmware_arms: Option<&[(FirmwareId, looklab_fit::hierarchical::FirmwareArm)]>,
    sample_counts: looklab_schema::FitSampleCounts,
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
        if let Some(covariance) = covariance {
            if covariance.parameter_ids != crm.parameter_ids() {
                return Err(WorkerError::Data(
                    "response covariance inventory differs from CRM".to_owned(),
                ));
            }
            let bytes = covariance
                .to_json()
                .map_err(|error| WorkerError::Data(error.to_string()))?;
            artifacts.push(store_binding(config, &bytes, ArtifactRole::Covariance)?);
        }
    }
    if stage == RealizationStage::Native || crm.is_some() || state.local_firmware.is_some() {
        let params = realization_params(
            target,
            member,
            version,
            crm,
            clip_k,
            family_firmware,
            firmware_arms,
            state.firmware_reference,
            state.local_firmware,
        )?;
        if crm.is_none() {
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
        state,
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
        realization_params_version: version.get(),
        control_response_version: crm.map_or(0, |crm| crm.version),
        clip_k: if clip_k.is_finite() && clip_k > 0.0 {
            clip_k
        } else {
            0.03
        },
        fit_sample_counts: Some(sample_counts),
        status,
        status_reason: None,
        safety,
        artifacts: &artifacts,
        dependencies: &edges,
    };
    let version = model_store::insert_realization_revision(conn, &revision, now).await?;
    model_store::record_realization_fit_contributions(
        conn,
        &looklab_schema::RealizationRevisionId::for_version(
            &looklab_schema::BodyRealizationVersionId {
                realization: member.realization.clone(),
                version,
                target: target.clone(),
            },
        ),
        stage,
        membership,
    )
    .await?;
    Ok(version)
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

#[allow(clippy::too_many_arguments)]
fn realization_params(
    target: &FamilyTargetId,
    member: &ScopeMember,
    version: RealizationVersion,
    crm: Option<&ControlResponseModel>,
    clip_k: f64,
    firmware: &[(FirmwareId, [f64; 2])],
    firmware_arms: Option<&[(FirmwareId, looklab_fit::hierarchical::FirmwareArm)]>,
    firmware_reference: Option<&FirmwareId>,
    local_firmware: Option<&looklab_fit::LocalFirmwareReport>,
) -> Result<MatchRealizationParams> {
    use looklab_fit::hierarchical::FirmwareArm;
    let in_scope = |id: &FirmwareId| id.body == member.body && id.epoch == member.realization.epoch;
    let mut firmware_not_estimated = Vec::new();
    let mut firmware: Vec<_> = match firmware_arms {
        Some(arms) => arms
            .iter()
            .filter(|(id, _)| in_scope(id))
            .filter_map(|(id, arm)| {
                let (offset, state) = match arm {
                    FirmwareArm::Reference => {
                        ([0.0; 2], looklab_schema::FirmwareEntryState::Reference)
                    }
                    FirmwareArm::Estimated { offset, evidence } => (
                        *offset,
                        looklab_schema::FirmwareEntryState::Estimated {
                            evidence: *evidence,
                        },
                    ),
                    FirmwareArm::NotEstimated(reason) => {
                        firmware_not_estimated.push(looklab_schema::FirmwareNotEstimated {
                            firmware: schema_firmware_id(id),
                            reason: *reason,
                        });
                        return None;
                    }
                };
                Some(FirmwareOffset {
                    firmware: schema_firmware_id(id),
                    t_shift: offset[0],
                    log_g_shift: offset[1],
                    state: Some(state),
                })
            })
            .collect(),
        None => firmware
            .iter()
            .filter(|(id, _)| local_firmware.is_some() || Some(id) != firmware_reference)
            .map(|(id, offset)| (id, *offset))
            .chain(
                firmware_reference
                    .filter(|_| local_firmware.is_none())
                    .map(|reference| (reference, [0.0; 2])),
            )
            .filter(|(id, _)| in_scope(id))
            .map(|(id, offset)| FirmwareOffset {
                firmware: schema_firmware_id(id),
                t_shift: offset[0],
                log_g_shift: offset[1],
                state: None,
            })
            .collect(),
    };
    firmware.sort_unstable_by(|left, right| left.firmware.cmp(&right.firmware));
    firmware_not_estimated.sort_unstable_by(|left, right| left.firmware.cmp(&right.firmware));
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
        firmware_binding: local_firmware.map(local_firmware_binding).or_else(|| {
            firmware_reference.map(|reference| looklab_schema::FirmwareBinding {
                owner: looklab_schema::FirmwareOwner::PinnedFamily,
                reference: Some(schema_firmware_id(reference)),
            })
        }),
        firmware_not_estimated,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum EvidenceDependencyPartition {
    Training,
    TrainingAndReserved,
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
    selection: EvidenceDependencyPartition,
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
                .is_some_and(|partition| {
                    !partition.training_groups.contains(&group)
                        && !(selection == EvidenceDependencyPartition::TrainingAndReserved
                            && partition.assessment.contains(&group))
                })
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
        hasher.update(pool.resources.schema.source().as_bytes());
        hasher.update(pool.transforms.version().to_le_bytes());
        let partition = partitions.get(&(pool.body.clone(), pool.realization.clone()));
        for image in &pool.images {
            hash_fit_image_identity(&mut hasher, pool, image, scores)?;
            if let Some(unit) =
                partition.and_then(|partition| partition.holdout.get(&image.image.id))
            {
                hasher.update(unit.key());
            }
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

#[derive(Clone, Copy)]
struct PublishedExposureOrigin {
    sd: looklab_model::file::ExposureOriginSd,
    set: looklab_model::file::ExposureOriginSetId,
}

fn exposure_origin_set(
    calibration: looklab_schema::CalibrationVersionId,
    families: &[FamilyTargetId],
) -> looklab_model::file::ExposureOriginSetId {
    let mut ids: Vec<_> = families.iter().map(|target| &target.family).collect();
    ids.sort_unstable();
    ids.dedup();
    let mut hash = Sha256::new();
    hash.update(b"calibration exposure reference v1");
    hash.update(calibration.digest().as_bytes());
    for id in ids {
        let bytes = id.as_str().as_bytes();
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    looklab_model::file::ExposureOriginSetId::from_digest(hash.finalize().into())
}

fn local_exposure_origin_set(target: &FamilyTargetId) -> looklab_model::file::ExposureOriginSetId {
    let mut hash = Sha256::new();
    hash.update(b"local family exposure reference v1");
    hash.update(target.version.get().to_le_bytes());
    hash.update(target.family.as_str().as_bytes());
    looklab_model::file::ExposureOriginSetId::from_digest(hash.finalize().into())
}

fn look_document(
    look: &LookSlug,
    version: u32,
    family: &looklab_fit::hierarchical::FamilyParameters,
    maker: &str,
    provenance: &Provenance,
    origin: Option<PublishedExposureOrigin>,
) -> Result<(LookDocument, Vec<u8>)> {
    let identity = identity(look.as_str(), &format!("{version}.0.0"))?;
    let mut document = LookDocument::from_look(identity, family.look.clone())?;
    document.file.provenance = provenance.clone();
    document.file.regularization = looklab_model::file::Regularization::recorded(
        family.lambdas.tone,
        family.lambdas.tint,
        family.lambdas.grl,
        family.lambdas.residual,
    );
    document.file.rendering = Some(CameraRendering {
        maker: maker.to_owned(),
        name: look.as_str().to_owned(),
    });
    if family.probe_covariance_absence.is_some() {
        let bytes = document.encode()?;
        return Ok((document, bytes));
    }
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
        post_covariance_states: family
            .probes
            .probes
            .iter()
            .map(|probe| probe.post_covariance_state)
            .collect(),
        probe_sampling_covariance: family
            .probes
            .probes
            .iter()
            .map(|probe| probe.sampling_covariance)
            .collect(),
        probe_model_error: Some(ProbeCovariance::new(
            count,
            family
                .probes
                .probes
                .iter()
                .flat_map(|probe| probe.model_error.pre.into_iter().flatten())
                .collect(),
        )?),
        probe_model_error_post: Some(ProbeCovariance::new(
            count,
            family
                .probes
                .probes
                .iter()
                .flat_map(|probe| probe.model_error.post.into_iter().flatten())
                .collect(),
        )?),
        fit_covariance: family
            .probes
            .probes
            .first()
            .map_or_else(Default::default, |probe| probe.fit_covariance),
        band_factor: family
            .probes
            .probes
            .first()
            .map_or_else(Default::default, |probe| probe.band_factor),
        probe_bias: Some(ProbeScalars::new(bias)?),
        probe_sigma: Some(ProbeScalars::new(sigma)?),
        probe_sigma_post: Some(ProbeScalars::new(sigma_post)?),
        probe_pre_reliable: Some(ProbeScalars::new(pre_reliable)?),
        support: Some(ProbeScalars::new(support)?),
        density: Some(Density::new(density)?),
    })?;
    document.file.uncertainty.probe_uncertainty_method = family
        .probes
        .probes
        .first()
        .map_or_else(Default::default, |probe| probe.uncertainty_method);
    document.file.uncertainty.calibration_covariance = family
        .probes
        .probes
        .first()
        .map_or_else(Default::default, |probe| probe.calibration_covariance);
    document.file.uncertainty.exposure_origin_sd = origin
        .map(|origin| origin.sd)
        .or(family.probes.exposure_origin_sd);
    document.file.uncertainty.exposure_origin_set = origin.map(|origin| origin.set);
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
                uncertainty_method: probe.uncertainty_method,
                calibration_covariance: probe.calibration_covariance,
                fit_covariance: probe.fit_covariance,
                band_factor: probe.band_factor,
                sampling_covariance: probe.sampling_covariance,
                post_covariance_state: probe.post_covariance_state,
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
    output_space: looklab_color::RgbSpace,
    clip_k: f64,
    origin: Option<PublishedExposureOrigin>,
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
                    uncertainty_method: probe.uncertainty_method,
                    calibration_covariance: probe.calibration_covariance,
                    fit_covariance: probe.fit_covariance,
                    band_factor: probe.band_factor,
                    sampling_covariance: probe.sampling_covariance,
                    post_covariance_state: probe.post_covariance_state,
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
                    origin_sigma_post_clip: if feasible {
                        looklab_trust::gates::origin_sigma_post_clip(
                            origin.map(|origin| origin.sd),
                            |ev| {
                                post_clip(look, xyz[id].scale(libm::exp2(ev)), output_space, clip_k)
                                    .to_array()
                            },
                        )
                    } else {
                        0.0
                    },
                    exposure_origin_set: origin.map(|origin| origin.set),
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

fn saved_family_operand<'a>(
    family: &LookId,
    snapshot: &'a TargetSnapshot,
) -> SavedFamilyOperand<'a> {
    SavedFamilyOperand {
        target: FamilyTargetId {
            family: family.clone(),
            version: TargetVersion::new(snapshot.record.version)
                .expect("a loaded family target has a positive version"),
        },
        look: &snapshot.look,
        record: &snapshot.record,
    }
}

/// The gate of a family's first release under `designation`: the previous release in the
/// new exposure gauge, for root non-regression only.
#[allow(clippy::too_many_arguments)]
fn reanchor_release(
    params: &TrustParams,
    designation: &admin::GaugeDesignation,
    shift: Option<&GaugeShift>,
    previous: &TargetSnapshot,
    candidate: &VersionProbes,
    root_observations: Vec<RootObservation>,
    gauge_value: f64,
    bound: Option<&BoundRootComparisons>,
) -> Result<(GateReport, GatedUnion, GaugeDesignationUse)> {
    let delta_xi = shift.map_or(0.0, |shift| shift.delta_xi);
    let gate_input = GateInput {
        candidate: candidate.clone(),
        previous: stored_estimates(
            &previous.look,
            &previous.record,
            gauge_value + delta_xi,
            looklab_model::output::REFERENCE_CLIP_K,
        )?,
        anchor: VersionProbes::default(),
        root_observations,
        gated_since_anchor: previous.record.gated_since_anchor.clone(),
    };
    let gate = match bound {
        Some(bound) => gate_reanchor_bound(params, &gate_input, bound),
        None => gate_reanchor(params, &gate_input),
    };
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

fn stored_estimates(
    look: &Look,
    record: &ReleaseRecord,
    gauge: f64,
    reference_clip: f64,
) -> Result<VersionProbes> {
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
            uncertainty_method: stored.uncertainty_method,
            calibration_covariance: stored.calibration_covariance,
            fit_covariance: stored.fit_covariance,
            band_factor: stored.band_factor,
            sampling_covariance: stored.sampling_covariance,
            post_covariance_state: stored.post_covariance_state,
            pre_clip: if feasible {
                look.eval(input).to_array()
            } else {
                [f64::NAN; 3]
            },
            sigma_pre_clip: if feasible { stored.sigma } else { f64::MAX },
            post_clip: if feasible {
                post_clip(
                    look,
                    input,
                    looklab_model::output::REFERENCE_OUTPUT_PIN.space(),
                    reference_clip,
                )
                .to_array()
            } else {
                [f64::NAN; 3]
            },
            sigma_post_clip: if feasible {
                stored.sigma_post
            } else {
                f64::MAX
            },
            origin_sigma_post_clip: if feasible {
                looklab_trust::gates::origin_sigma_post_clip(record.exposure_origin_sd, |ev| {
                    post_clip(
                        look,
                        input.scale(libm::exp2(ev)),
                        looklab_model::output::REFERENCE_OUTPUT_PIN.space(),
                        reference_clip,
                    )
                    .to_array()
                })
            } else {
                0.0
            },
            exposure_origin_set: record.exposure_origin_set,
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
        uncertainty_method: record
            .probes
            .first()
            .map_or_else(Default::default, |probe| probe.uncertainty_method),
        calibration_covariance: record
            .probes
            .first()
            .map_or_else(Default::default, |probe| probe.calibration_covariance),
        fit_covariance: record
            .probes
            .first()
            .map_or_else(Default::default, |probe| probe.fit_covariance),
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
        cross_body_agreement_unassessed: None,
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

fn contributor_noise(
    contributors: &std::collections::HashMap<EffectiveContributorId, u32>,
    scales: &BTreeMap<ContributorId, f64>,
) -> ContributorNoise {
    contributors
        .iter()
        .filter_map(|(id, local)| {
            scales
                .get(&ContributorId(*local))
                .map(|value| (*id, *value))
        })
        .collect()
}

async fn record_pinned_fit_inputs(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    family: &FamilyParameters,
    fit: &looklab_fit::hierarchical::HierarchicalFit,
    sigma: ContributorNoise,
    aliases: &BTreeMap<looklab_trust::CredentialId, EffectiveContributorId>,
    now: i64,
) -> Result<()> {
    let pins = PinnedFitInputs {
        aliases: aliases
            .iter()
            .filter_map(|(credential, contributor)| {
                (*credential != contributor.representative() && sigma.contains_key(contributor))
                    .then_some((*credential, *contributor))
            })
            .collect(),
        log_sigma: sigma,
        lambdas: family.lambdas,
        firmware_references: fit
            .realizations
            .iter()
            .filter(|realization| realization.target == family.target)
            .filter_map(|realization| {
                realization
                    .firmware_reference
                    .as_ref()
                    .map(|reference| (realization.id.clone(), reference.clone()))
            })
            .collect(),
        firmware: fit
            .state
            .firmware
            .iter()
            .filter(|(id, _)| id.family == family.target.family)
            .cloned()
            .collect(),
        firmware_arms: fit
            .firmware_arms
            .iter()
            .filter(|(id, _)| id.family == family.target.family)
            .cloned()
            .collect(),
    };
    let hash = store_binding(
        config,
        &serde_json::to_vec(&pins)?,
        ArtifactRole::PinnedFitInputs,
    )?
    .sha256;
    model_store::record_pinned_fit_inputs(conn, &family.target, hash, now).await?;
    Ok(())
}

async fn load_pinned_fit_inputs(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    target: &FamilyTargetId,
) -> Result<Option<(Sha256Hex, PinnedFitInputs)>> {
    let mut conn = db_pool.acquire().await?;
    let hash = model_store::pinned_fit_inputs(&mut conn, target).await?;
    let Some(hash) = hash else { return Ok(None) };
    let bytes = read_blob(config, &hash)?;
    if Sha256Hex::from_bytes(Sha256::digest(&bytes).into()) != hash {
        return Err(WorkerError::Data(format!(
            "{} pinned fit inputs do not match their hash",
            target.to_key()
        )));
    }
    if let Ok(pins) = serde_json::from_slice(&bytes) {
        return Ok(Some((hash, pins)));
    }
    let legacy: LegacyPinnedFitInputs = serde_json::from_slice(&bytes)?;
    let mut firmware = Vec::new();
    for (id, shift) in legacy.firmware {
        let realizations = match id.realization {
            Some(realization) => vec![realization],
            None => {
                let sims: Vec<String> = sqlx::query_scalar(
                    "SELECT DISTINCT subject.native_sim
                     FROM model_subjects subject
                     JOIN model_realization_revisions revision ON revision.subject_key = subject.key
                     WHERE revision.family = ? AND revision.target_version = ?
                       AND subject.body = ? AND subject.epoch = ?",
                )
                .bind(id.family.as_str())
                .bind(i64::from(target.version.get()))
                .bind(id.firmware.body.as_str())
                .bind(i64::from(id.firmware.epoch.get()))
                .fetch_all(&mut *conn)
                .await?;
                sims.into_iter()
                    .map(|sim| {
                        Ok(BodyRealizationId {
                            body: id.firmware.body.clone(),
                            epoch: id.firmware.epoch,
                            native_sim: looklab_schema::SimKey::new(sim.as_str())
                                .map_err(|error| WorkerError::Data(error.to_string()))?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?
            }
        };
        firmware.extend(realizations.into_iter().map(|realization| {
            (
                FamilyFirmwareId {
                    family: id.family.clone(),
                    realization,
                    firmware: id.firmware.clone(),
                },
                shift,
            )
        }));
    }
    Ok(Some((
        hash,
        PinnedFitInputs {
            log_sigma: legacy.log_sigma,
            aliases: legacy.aliases,
            lambdas: legacy.lambdas,
            firmware,
            firmware_references: Vec::new(),
            firmware_arms: Vec::new(),
        },
    )))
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
    let mut seen = BTreeSet::new();
    for entry in touched {
        if !seen.insert((entry.body.clone(), entry.epoch)) {
            continue;
        }
        bundle::refresh_epoch(
            db_pool,
            config,
            ownership,
            entry.snapshot_version,
            &entry.snapshot_root,
            &entry.body,
            entry.epoch,
            entry.published_state_version,
        )
        .await?;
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
            firmware_not_estimated: Vec::new(),
            firmware_binding: None,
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
            native_discrepancy: Default::default(),
        }
    }

    fn saved_firmware(body: &SchemaBodyId) -> FamilyFirmwareId {
        FamilyFirmwareId {
            family: family(),
            realization: BodyRealizationId {
                body: body.clone(),
                epoch: ControlEpochId::new(1),
                native_sim: SimKey::new(SIM).expect("sim"),
            },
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
                    state: StoredFitState {
                        firmware: &[(saved_firmware(&body), [0.1, 0.01])],
                        firmware_reference: None,
                        local_firmware: None,
                        profiled_log_sigma: &BTreeMap::new(),
                        fit_rows: &[],
                        response_coefficients: &[],
                        pooled_cap: false,
                        recipe_local_modes: None,
                        capture_nuisances: &[],
                        native_not_fitted: None,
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
                    fit_sample_counts: None,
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

    #[test]
    fn conditional_local_scope_cannot_take_a_family_owned_table() {
        let member = ScopeMember {
            body: body(),
            realization: realization(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let mut plan = FamilyPlan {
            family: LookSlug::new(FAMILY).unwrap(),
            family_id: family(),
            head: None,
            kind: PlanKind::Qualified,
            members: Vec::new(),
            nonmembers: vec![member.clone()],
            missing: Vec::new(),
            cohort_report: None,
        };
        let mut pins = PinnedFitInputs {
            log_sigma: BTreeMap::new(),
            aliases: BTreeMap::new(),
            lambdas: StageLambdas::default(),
            firmware: vec![(saved_firmware(&second_body()), [0.1, 0.01])],
            firmware_references: Vec::new(),
            firmware_arms: Vec::new(),
        };
        assert!(local_firmware_scope(&plan, &target(), &member, &pins).is_ok());
        pins.firmware.push((saved_firmware(&body()), [0.0; 2]));
        assert!(local_firmware_scope(&plan, &target(), &member, &pins).is_err());
        pins.firmware.pop();
        plan.members.push(member.clone());
        assert!(local_firmware_scope(&plan, &target(), &member, &pins).is_err());
        plan.members.clear();
        let mut foreign = member.clone();
        foreign.realization.native_sim = SimKey::new("another").unwrap();
        assert!(local_firmware_scope(&plan, &target(), &foreign, &pins).is_err());
    }

    #[tokio::test]
    async fn local_reference_is_stable_until_actual_training_loss() {
        let fixture = fixture().await;
        let mut first = saved_firmware(&fixture.realization.body).firmware;
        first.epoch = fixture.realization.epoch;
        let mut second = first.clone();
        second.version = OUT_OF_SCOPE_FIRMWARE.parse().unwrap();
        let mut tx = model_store::begin_immediate(&fixture.pool).await.unwrap();
        assert_eq!(
            bind_local_firmware_reference(
                &mut tx,
                &fixture.realization,
                &BTreeMap::from([(first.clone(), 2), (second.clone(), 1)]),
                1
            )
            .await
            .unwrap(),
            Some(first.clone())
        );
        assert_eq!(
            bind_local_firmware_reference(
                &mut tx,
                &fixture.realization,
                &BTreeMap::from([(first.clone(), 1), (second.clone(), 20)]),
                2
            )
            .await
            .unwrap(),
            Some(first.clone())
        );
        assert_eq!(
            bind_local_firmware_reference(
                &mut tx,
                &fixture.realization,
                &BTreeMap::from([(second.clone(), 3)]),
                3
            )
            .await
            .unwrap(),
            Some(second)
        );
        let reasons: Vec<String> = sqlx::query_scalar(
            "SELECT reason FROM model_firmware_reference_history WHERE subject_key = ? ORDER BY id",
        )
        .bind(SubjectKey::for_realization(&fixture.realization).as_str())
        .fetch_all(&mut *tx)
        .await
        .unwrap();
        assert_eq!(reasons, ["initial_fit", "reference_lost"]);
    }

    #[test]
    fn recipe_predecessor_requires_the_exact_native_effective_table() {
        let member = ScopeMember {
            body: body(),
            realization: realization(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let scope = looklab_fit::LocalFirmwareScope {
            realization: member.realization.clone(),
            target: target(),
        };
        let reference = saved_firmware(&body()).firmware;
        let mut other = reference.clone();
        other.version = OUT_OF_SCOPE_FIRMWARE.parse().unwrap();
        let mut unknown = reference.clone();
        unknown.version = "99.99".parse().unwrap();
        let entry = |firmware: &looklab_fit::FirmwareId, offset: Option<[f64; 2]>, status: &str| {
            serde_json::json!({
                "firmware": firmware, "offset": offset, "status": status,
                "eligible_training_units": 2, "retained_native_rows": 300,
                "matched_training_units": [2, 2], "rank": null, "boundary_dependent_rank": false,
                "precision": "not_assessed", "heldout": null,
            })
        };
        let report: looklab_fit::LocalFirmwareReport = serde_json::from_value(serde_json::json!({
            "scope": scope, "reference": reference, "covariance": null,
            "entries": [
                entry(&reference, Some([0.0; 2]), "structural_reference"),
                entry(&other, Some([0.2, -0.01]), "conditional_predictive_offset"),
                entry(&unknown, None, "no_free_arm"),
            ],
        }))
        .unwrap();
        let version = RealizationVersion::new(1).unwrap();
        let mut params = realization_params(
            &scope.target,
            &member,
            version,
            None,
            1.0,
            &local_firmware_effective(&report),
            report.arms().as_deref(),
            report.reference.as_ref(),
            Some(&report),
        )
        .unwrap();
        assert!(
            validate_local_native_firmware_projection(&scope, version, &report, &params).is_ok()
        );
        assert_eq!(
            params.firmware_offset(Some(&schema_firmware_id(&other))),
            Ok(Some([0.2, -0.01]))
        );
        assert!(
            params
                .firmware
                .iter()
                .all(|entry| entry.firmware != schema_firmware_id(&unknown))
        );
        assert!(params.typed_firmware());
        assert_eq!(
            params.firmware_not_estimated,
            vec![looklab_schema::FirmwareNotEstimated {
                firmware: schema_firmware_id(&unknown),
                reason: looklab_schema::NotEstimatedReason::NoFreeArm,
            }]
        );
        assert!(matches!(
            params
                .firmware
                .iter()
                .find(|entry| entry.firmware == schema_firmware_id(&other))
                .and_then(|entry| entry.state),
            Some(looklab_schema::FirmwareEntryState::Estimated { evidence })
                if evidence.training_identification == looklab_schema::TrainingIdentification::Resolved
        ));
        params
            .firmware
            .iter_mut()
            .find(|entry| entry.firmware == schema_firmware_id(&other))
            .unwrap()
            .t_shift = 0.0;
        assert!(
            validate_local_native_firmware_projection(&scope, version, &report, &params).is_err()
        );
    }

    #[test]
    fn local_fit_resume_does_not_invent_a_reference_or_accept_another_target() {
        let realization = realization();
        let target = target();
        let firmware = saved_firmware(&body());
        let report = looklab_fit::LocalFirmwareReport {
            scope: looklab_fit::LocalFirmwareScope {
                target: target.clone(),
                realization: realization.clone(),
            },
            reference: Some(firmware.firmware.clone()),
            entries: Vec::new(),
            covariance: None,
        };
        // Continuation state can contain an unqualified zero; only the report
        // authorizes an effective offset, including the structural reference.
        let bytes = serde_json::to_vec(&serde_json::json!({"state": {
            "firmware": [(firmware.clone(), [0.0; 2])],
            "firmware_reference": firmware.firmware,
            "local_firmware": report,
        }}))
        .unwrap();
        let (effective, binding) = decode_fit_firmware(&bytes, &realization, &target).unwrap();
        assert!(effective.is_empty());
        assert_eq!(
            binding.unwrap().owner,
            looklab_schema::FirmwareOwner::ConditionalRealization
        );
        let mut foreign = target.clone();
        foreign.version = TargetVersion::new(2).unwrap();
        assert!(decode_fit_firmware(&bytes, &realization, &foreign).is_err());
    }

    #[tokio::test]
    async fn fit_options_bind_and_reanchor_the_subject_firmware_reference() {
        let fixture = fixture().await;
        insert_in_scope_contribution(&fixture, &[0, 1]).await;
        insert_out_of_scope_contribution(&fixture).await;
        let look = LookSlug::new(FAMILY).unwrap();
        let member = ScopeMember {
            body: fixture.realization.body.clone(),
            realization: fixture.realization.clone(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let plan = FamilyPlan {
            family: look.clone(),
            family_id: family(),
            head: None,
            kind: PlanKind::Seed,
            members: vec![member.clone()],
            nonmembers: Vec::new(),
            missing: Vec::new(),
            cohort_report: None,
        };
        let load = || {
            crate::pool::build(
                &fixture.pool,
                &fixture.config,
                &member.body,
                &look,
                &member.realization,
                &member.scope,
            )
        };
        let mut input = looklab_fit::synth::multi_body(&looklab_fit::synth::MultiBodyConfig {
            bodies: 1,
            images_per_body: 1,
            look_families: 1,
            ..Default::default()
        })
        .body_data();
        input.bodies[0].realizations[0].id = member.realization.clone();
        let bind = async |pool: LookPool| {
            let mut options = HierOptions::default();
            bind_firmware_references(
                &fixture.pool,
                &fixture.config,
                &mut options,
                &input,
                [(&plan, &member, &pool)],
            )
            .await
            .unwrap();
            options.firmware_references[&member.realization]
                .version
                .clone()
        };
        let old: looklab_schema::FirmwareVersion = FIRMWARE.parse().unwrap();
        let new: looklab_schema::FirmwareVersion = OUT_OF_SCOPE_FIRMWARE.parse().unwrap();
        assert_eq!(bind(load().await.unwrap()).await, old);
        insert_out_of_scope_contribution(&fixture).await;
        insert_out_of_scope_contribution(&fixture).await;
        assert_eq!(bind(load().await.unwrap()).await, old);
        let mut surviving = load().await.unwrap();
        surviving
            .images
            .retain(|image| image.contribution.firmware == OUT_OF_SCOPE_FIRMWARE);
        // Rows the fit cannot use still hold the reference; only withdrawal or rejection
        // releases it (docs/02 §4.2).
        assert_eq!(bind(surviving).await, old);
        sqlx::query("UPDATE contributions SET status = 'withdrawn' WHERE firmware_version = ?")
            .bind(FIRMWARE)
            .execute(&fixture.pool)
            .await
            .unwrap();
        assert_eq!(bind(load().await.unwrap()).await, new);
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
        insert_target_manifest_for(fixture, Look::colorimetric()).await;
    }

    async fn insert_target_manifest_for(
        fixture: &CohortFixture,
        look: Look,
    ) -> Vec<ArtifactBinding> {
        let document = LookDocument::from_look(
            identity(family().as_str(), "1.0.0").expect("identity"),
            look,
        )
        .expect("look document");
        let document = document.encode().expect("look bytes");
        let look_artifact =
            store_artifact(&fixture.config, LOOK_ARTIFACT, &document).expect("look artifact");
        let release = ReleaseRecord {
            version: 1,
            gauge: 1.0,
            gauge_convention: GaugeConvention::Relative,
            anchor: 1,
            clip_k: 0.03,
            output_space: looklab_fit::RgbSpace::Srgb,
            probes: Vec::new(),
            exposure_origin_sd: None,
            exposure_origin_set: None,
            gated_since_anchor: GatedUnion::default(),
            converged: true,
            gate: Some(gate_release(&TrustParams::default(), &GateInput::default())),
            approximation_p95: None,
            target: ReleaseTarget::Fitted,
            held_out_refit: HeldOutRefit::Unflagged,
            holdout_measurements: None,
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
        target_artifact_bindings(&document)
    }

    #[tokio::test]
    async fn subject_noise_is_retained_by_the_realization_not_its_family_pin() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        record_seed_cohort(&fixture.pool).await;
        let subject = second_realization();
        let member = ScopeMember {
            body: subject.body.clone(),
            realization: subject.clone(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let data = looklab_fit::synth::multi_body(&looklab_fit::synth::MultiBodyConfig {
            bodies: 1,
            images_per_body: 1,
            samples_per_image: 20,
            look_families: 1,
            exposure_modes: 1,
            wb_modes: 1,
            noise_ucs: 0.15,
            ..looklab_fit::synth::MultiBodyConfig::default()
        });
        let mut input = data.body_data();
        let look = data.truths[0].1.clone();
        let target_artifacts = insert_target_manifest_for(&fixture, look.clone()).await;
        input.families = vec![FamilyData::pinned(fixture.target.clone(), look)];
        let body = &mut input.bodies[0];
        body.id = member.body.clone();
        body.transform = InputTransform::prior(
            looklab_body::BodyId::new(member.body.as_str()).unwrap(),
            TransformVersion::new(1),
            looklab_body::BodyPrior {
                source: looklab_body::A0Source::Dng,
                a0_a: data.bodies[0].a0,
                a0_d65: data.bodies[0].a0,
            },
        );
        let realization = &mut body.realizations[0];
        realization.id = member.realization.clone();
        realization.target = fixture.target.clone();
        realization.images[0].firmware.body = member.body.clone();
        let local = realization.images[0].image.contributor;
        let family_contributor =
            EffectiveContributorId::from(looklab_trust::CredentialId::from_u128(1));
        let subject_contributor =
            EffectiveContributorId::from(looklab_trust::CredentialId::from_u128(2));
        let pins = PinnedFitInputs {
            log_sigma: BTreeMap::from([(family_contributor, 0.2)]),
            aliases: BTreeMap::new(),
            lambdas: StageLambdas::default(),
            firmware: Vec::new(),
            firmware_references: Vec::new(),
            firmware_arms: Vec::new(),
        };
        let store =
            |role, bytes: Vec<u8>| store_binding(&fixture.config, &bytes, role).expect("artifact");
        let fit_pin = store(
            ArtifactRole::PinnedFitInputs,
            serde_json::to_vec(&pins).unwrap(),
        );
        let transform = store(
            ArtifactRole::InputTransform,
            serde_json::to_vec(&body.transform).unwrap(),
        );
        let gauge = store(
            ArtifactRole::Gauge,
            serde_json::to_vec(&gauge_artifact(&member.body)).unwrap(),
        );
        let mut conn = fixture.pool.acquire().await.unwrap();
        model_store::record_pinned_fit_inputs(&mut conn, &fixture.target, fit_pin.sha256, 0)
            .await
            .unwrap();
        let body_version =
            model_store::reserve_body_state(&mut conn, &member.body, BodyStateStage::Published, 0)
                .await
                .unwrap();
        model_store::insert_body_state(
            &mut conn,
            &BodyStateRecord {
                body: member.body.clone(),
                version: body_version,
                stage: BodyStateStage::Published,
                pins: BodyStatePins {
                    profile: None,
                    input_transform: transform,
                    body_params: ArtifactBinding {
                        sha256: store_body_params(&fixture.config, &member.body),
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
        .unwrap();
        let options = HierOptions {
            pinned_lambdas: BTreeMap::from([(fixture.target.clone(), pins.lambdas)]),
            body_pin: BodyPin::Published(vec![BodyResume {
                id: member.body.clone(),
                state: BodyWarmStart {
                    delta: data.bodies[0].truth_delta,
                    exposure: vec![],
                    wb: vec![],
                },
            }]),
            ..HierOptions::default()
        };
        let fit = fit_realizations(&input, &options).expect("conditional fit");
        assert!(fit.numerically_publishable());
        let noise = contributor_noise(
            &std::collections::HashMap::from([(subject_contributor, local.0)]),
            &fit.profiled_sigma,
        );
        let persisted = BTreeMap::from([(
            member.body.clone(),
            PersistedBody {
                native: None,
                published: body_version,
                gauge: gauge.sha256,
                transform_version: 1,
            },
        )]);
        let (native, _) = persist_realization(
            &mut conn,
            &fixture.config,
            &fixture.target,
            &member,
            &ControlEvidence::default(),
            &fit,
            &persisted,
            &target_artifacts,
            &EvidenceMembership::default(),
            &[],
            &[],
            &[],
            RealizationWrites::Native,
            Some((&noise, &noise)),
            CandidateSafety {
                numerical: SafetyCheck::Passed,
                release_gates: SafetyCheck::Passed,
            },
            0,
        )
        .await
        .expect("realization revision");
        let revision = RealizationRevisionId::for_version(&BodyRealizationVersionId {
            realization: member.realization,
            version: native.unwrap(),
            target: fixture.target.clone(),
        });
        let artifacts =
            model_store::artifacts(&mut conn, "realization_revision", revision.as_str())
                .await
                .unwrap();
        let provenance = artifacts
            .iter()
            .find(|artifact| artifact.role == ArtifactRole::FitResume)
            .unwrap();
        #[derive(Deserialize)]
        struct RevisionFit {
            state: RevisionNoise,
        }
        #[derive(Deserialize)]
        struct RevisionNoise {
            profiled_log_sigma: ContributorNoise,
        }
        let recorded: RevisionFit =
            serde_json::from_slice(&read_blob(&fixture.config, &provenance.sha256).unwrap())
                .unwrap();
        let scale = recorded.state.profiled_log_sigma[&subject_contributor];
        assert!((scale - libm::log(1.5)).abs() > 0.05, "{scale}");
        assert_eq!(
            model_store::pinned_fit_inputs(&mut conn, &fixture.target)
                .await
                .unwrap(),
            Some(fit_pin.sha256)
        );
    }

    #[tokio::test]
    async fn pinned_fit_publishes_excluded_and_used_sample_counts() {
        use looklab_color::{RgbSpace, Xyz};
        use looklab_model::{LookInput, Tone};
        use looklab_samples::{SampleFlags, SampleSet};

        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        let realization = second_realization();
        let member = ScopeMember {
            body: realization.body.clone(),
            realization: realization.clone(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let seed = 0x5eed_0f11;
        let data = looklab_fit::synth::dataset(&looklab_fit::synth::SynthConfig {
            seed,
            images: 1,
            samples_per_image: 80,
            noise_ucs: 0.2,
            clip_k: 0.03,
            space: RgbSpace::Srgb,
            ..Default::default()
        });
        let mut image = data.images[0].clone();
        let outside = [1.0e-6, 1.04e-6, 1.04e-6];
        let mut header = image.samples.header().clone();
        let mut in_rgb = image.samples.in_rgb().to_vec();
        let mut out_rgb = image.samples.out_rgb().to_vec();
        let mut density = image.samples.density_w().to_vec();
        let mut flags = image.samples.flags().to_vec();
        in_rgb.push(outside);
        out_rgb.push([RgbSpace::Srgb.decode(1.0 / 255.0) as f32; 3]);
        density.push(1.0);
        flags.push(SampleFlags::NONE);
        header.n = 81;
        image.samples = SampleSet::new(header, in_rgb, out_rgb, density, flags)
            .unwrap()
            .into();
        let mut look = Look::colorimetric_spline().unwrap();
        let xyz = Xyz::from_array(image.transform.mul_vec(outside.map(f64::from)));
        let values = look.layer_values(&LookInput::new(xyz));
        let Tone::Spline { c0, beta } = look.tone else {
            unreachable!();
        };
        look.tone = Tone::spline(c0 - values.t - 1e-6, beta).unwrap();
        let artifacts = insert_target_manifest_for(&fixture, look.clone()).await;
        let transform = InputTransform::prior(
            looklab_body::BodyId::new(member.body.as_str()).unwrap(),
            TransformVersion::new(1),
            looklab_body::BodyPrior {
                source: looklab_body::A0Source::Dng,
                a0_a: image.transform,
                a0_d65: image.transform,
            },
        );
        let options = HierOptions {
            fit: FitOptions {
                seed,
                max_samples_per_image: usize::MAX,
                hessian_samples: usize::MAX,
                max_sweeps: 20,
                sweep_budget: f64::MAX,
                run_gcv: false,
                ..FitOptions::default()
            },
            outer_iterations: 3,
            body_pin: BodyPin::Native(vec![BodyResume {
                id: member.body.clone(),
                state: BodyWarmStart {
                    delta: transform.delta(),
                    exposure: vec![],
                    wb: vec![],
                },
            }]),
            ..HierOptions::default()
        };
        let input = HierInput {
            families: vec![FamilyData::pinned(fixture.target.clone(), look)],
            bodies: vec![BodyData {
                id: member.body.clone(),
                transform: transform.clone(),
                default_mode: ExposureModeId(0),
                default_wb_mode: WbModeClass(0),
                charts: vec![],
                warm: None,
                realizations: vec![RealizationData {
                    id: realization.clone(),
                    target: fixture.target.clone(),
                    model: None,
                    images: vec![HierImage {
                        image,
                        firmware: looklab_fit::hierarchical::FirmwareId::new(
                            member.body.clone(),
                            realization.epoch,
                            "1.1",
                        )
                        .unwrap(),
                        wb_mode: WbModeClass(0),
                    }],
                    warm: None,
                }],
            }],
        };
        let fit = fit_realizations(&input, &options).expect("pinned Look fit");
        assert!(
            fit.numerically_publishable(),
            "{:?}",
            fit.diagnostics.limitations
        );
        let gauge = store_binding(
            &fixture.config,
            &serde_json::to_vec(&gauge_artifact(&member.body)).unwrap(),
            ArtifactRole::Gauge,
        )
        .unwrap();
        let transform_binding = store_binding(
            &fixture.config,
            &serde_json::to_vec(&transform).unwrap(),
            ArtifactRole::InputTransform,
        )
        .unwrap();
        let mut tx = model_store::begin_immediate(&fixture.pool).await.unwrap();
        let body_version =
            model_store::reserve_body_state(&mut tx, &member.body, BodyStateStage::Native, 0)
                .await
                .unwrap();
        model_store::insert_body_state(
            &mut tx,
            &BodyStateRecord {
                body: member.body.clone(),
                version: body_version,
                stage: BodyStateStage::Native,
                pins: BodyStatePins {
                    profile: None,
                    input_transform: transform_binding,
                    body_params: ArtifactBinding {
                        sha256: store_body_params(&fixture.config, &member.body),
                        role: ArtifactRole::BodyRealizationParams,
                    },
                    gauge,
                },
                dependencies: vec![],
            },
            &[],
            0,
        )
        .await
        .unwrap();
        let (version, _) = persist_realization(
            &mut tx,
            &fixture.config,
            &fixture.target,
            &member,
            &ControlEvidence::default(),
            &fit,
            &BTreeMap::from([(
                member.body.clone(),
                PersistedBody {
                    native: Some(body_version),
                    published: body_version,
                    gauge: gauge.sha256,
                    transform_version: 1,
                },
            )]),
            &artifacts,
            &EvidenceMembership::default(),
            &[],
            &[],
            &[],
            RealizationWrites::Native,
            None,
            CandidateSafety {
                numerical: SafetyCheck::Passed,
                release_gates: SafetyCheck::Passed,
            },
            0,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let mut conn = fixture.pool.acquire().await.unwrap();
        let stored = model_store::realization_revision(
            &mut conn,
            &RealizationRevisionId::for_version(&BodyRealizationVersionId {
                realization,
                version: version.unwrap(),
                target: fixture.target.clone(),
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            stored.fit_sample_counts,
            Some(looklab_schema::FitSampleCounts::pinned_look_domain(80, 1))
        );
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
        let identity = crate::pool::HoldoutIdentity::load(
            &mut fixture.pool.acquire().await.expect("connection"),
        )
        .await
        .expect("holdout identity");
        let mut training_pools = Vec::new();
        for (_, pool) in &member_pools {
            let partition = scoped_work::reserved_partition(pool, &identity).expect("partition");
            training_pools.push(training_pool(pool, &partition).expect("training pool"));
        }
        let roots = roots::load_family(&training_pools, &scores).expect("roots");
        (member_pools, training_pools, roots, scores)
    }

    /// Persists the standalone family fingerprint the worker compares before a fit.
    async fn persist_family_cache(fixture: &CohortFixture, plan: &FamilyPlan) {
        let (member_pools, training_pools, roots, scores) = standalone_cache(fixture, plan).await;
        let identity = crate::pool::HoldoutIdentity::load(
            &mut fixture.pool.acquire().await.expect("connection"),
        )
        .await
        .expect("holdout identity");
        let fingerprint = standalone_family_fingerprint(
            plan,
            &member_pools,
            &training_pools,
            &roots,
            &scores,
            &fit_options(&fixture.config),
            &identity,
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
    async fn admission_without_new_images_queues_qualified_calibration() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        insert_target_manifest(&fixture).await;
        record_seed_cohort(&fixture.pool).await;
        let (full, _) = insert_in_scope_contribution(&fixture, &[0, 1]).await;
        assert_eq!(family_plan(&fixture).await.kind, PlanKind::SeedAdvance);
        let baseline = dispatch_qualified_calibrations(&fixture).await;
        assert!(baseline.is_empty());

        record_admission_with_mask(&fixture, full).await;
        score_admitted_images(&fixture).await;
        let qualified_plan = family_plan(&fixture).await;
        assert_eq!(qualified_plan.kind, PlanKind::Qualified);

        let jobs = dispatch_qualified_calibrations(&fixture).await;
        assert_eq!(
            jobs.len(),
            1,
            "admission must queue calibration without new images"
        );
        assert_ne!(qualified_generation(&fixture).await, 0);
        assert!(!family_attempt(&fixture).await);
        assert_eq!(head_version(&fixture).await, 1);
    }

    #[tokio::test]
    async fn an_effective_admitted_mask_change_queues_another_qualified_calibration() {
        let fixture = fixture().await;
        insert_head(&fixture.pool, true).await;
        insert_target_manifest(&fixture).await;
        record_seed_cohort(&fixture.pool).await;
        let (full, reduced) = insert_in_scope_contribution(&fixture, &[0, 1]).await;
        record_admission_with_mask(&fixture, full).await;
        score_admitted_images(&fixture).await;
        let qualified_plan = family_plan(&fixture).await;
        assert_eq!(qualified_plan.kind, PlanKind::Qualified);
        let initial = dispatch_qualified_calibrations(&fixture).await;
        assert_eq!(initial.len(), 1);
        let generation = qualified_generation(&fixture).await;

        record_admission_with_mask(&fixture, reduced).await;
        score_admitted_images(&fixture).await;
        let changed_plan = family_plan(&fixture).await;
        assert_eq!(changed_plan.kind, PlanKind::Qualified);

        assert_eq!(qualified_generation(&fixture).await, generation + 1);
        let queued = dispatch_qualified_calibrations(&fixture).await;
        assert_eq!(queued.len(), 2, "a new mask must queue another calibration");
        assert!(queued.contains(&initial[0]));
        assert!(!family_attempt(&fixture).await);
        assert_eq!(head_version(&fixture).await, 1);
    }

    async fn qualified_generation(fixture: &CohortFixture) -> i64 {
        sqlx::query_scalar(
            "SELECT generation FROM model_calibration_pending WHERE lane = 'qualified' AND body = ?",
        )
        .bind(fixture.realization.body.as_str())
        .fetch_one(&fixture.pool)
        .await
        .unwrap()
    }

    async fn dispatch_qualified_calibrations(fixture: &CohortFixture) -> Vec<String> {
        scoped_work::dispatch(&fixture.pool, &fixture.config, &[], None)
            .await
            .unwrap();
        sqlx::query_scalar(
            "SELECT payload FROM jobs WHERE kind = 'calibration_release'
               AND json_extract(payload, '$.lane') = 'qualified'",
        )
        .fetch_all(&fixture.pool)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn expired_stalled_calibration_is_not_dispatched_until_evidence_changes() {
        let fixture = fixture().await;
        insert_in_scope_contribution(&fixture, &[0]).await;
        scoped_work::dispatch(&fixture.pool, &fixture.config, &[], None)
            .await
            .unwrap();
        let calibration_jobs = "SELECT COUNT(*) FROM jobs WHERE kind = 'calibration_release'";
        let count: i64 = sqlx::query_scalar(calibration_jobs)
            .fetch_one(&fixture.pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        // A stalled schedule written by an older worker can still have a finite due date.
        sqlx::query(
            "UPDATE model_calibration_schedule SET next_due = 0, waiting_reason = 'uncertified'",
        )
        .execute(&fixture.pool)
        .await
        .unwrap();
        sqlx::query("UPDATE jobs SET status = 'done' WHERE kind IN ('calibration_release', 'nightly_refit')")
            .execute(&fixture.pool)
            .await
            .unwrap();
        assert!(
            enqueue_pending(&fixture.pool, &fixture.config, now_unix())
                .await
                .unwrap()
                .is_none()
        );
        scoped_work::dispatch(&fixture.pool, &fixture.config, &[], None)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(calibration_jobs)
                .fetch_one(&fixture.pool)
                .await
                .unwrap(),
            1
        );

        insert_in_scope_contribution(&fixture, &[1]).await;
        let subject = SubjectKey::for_family(&family_plan(&fixture).await.family_id);
        model_store::note_evidence_arrival(
            &mut fixture.pool.acquire().await.unwrap(),
            &subject,
            now_unix(),
        )
        .await
        .unwrap();
        assert!(
            enqueue_pending(&fixture.pool, &fixture.config, now_unix())
                .await
                .unwrap()
                .is_some()
        );
        scoped_work::dispatch(&fixture.pool, &fixture.config, &[], None)
            .await
            .unwrap();
        assert_eq!(
            sqlx::query_scalar::<_, i64>(calibration_jobs)
                .fetch_one(&fixture.pool)
                .await
                .unwrap(),
            2
        );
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
    async fn a_patch_table_waits_for_illuminant_without_entering_photo_fits() {
        use looklab_samples::{
            InputSpace, OutputSpace, PatchId, PatchRow, PatchTable, PatchTableHeader, PrepVersion,
        };
        let fixture = fixture().await;
        insert_in_scope_contribution(&fixture, &[0]).await;
        let contribution: String =
            sqlx::query_scalar("UPDATE contributions SET kind = 'chart' RETURNING id")
                .fetch_one(&fixture.pool)
                .await
                .unwrap();
        sqlx::query("INSERT INTO grants (id, subject_credential, role_or_tier, granted_by, reason, granted_at)
            SELECT ?, credential_id, 'seeder', 'fixture', 'chart standing', 0 FROM contributions WHERE id = ?")
            .bind(uuid::Uuid::new_v4().to_string()).bind(&contribution)
            .execute(&fixture.pool).await.unwrap();
        let look = LookSlug::new(FAMILY).unwrap();
        let build = || {
            crate::pool::build(
                &fixture.pool,
                &fixture.config,
                &fixture.realization.body,
                &look,
                &fixture.realization,
                &EvidenceScope::Seed,
            )
        };
        let before = build().await.unwrap();
        let rows: Vec<_> = (0..24)
            .map(|id| PatchRow {
                id: PatchId::new(id),
                in_mean: [0.18; 3],
                in_std: [0.01; 3],
                out_mean: [0.18; 3],
                out_std: [0.01; 3],
            })
            .collect();
        let patches = PatchTable::new(
            PatchTableHeader {
                n: 24,
                input_space: InputSpace::CameraRgbWbLinear,
                output_space: OutputSpace::Srgb,
                prep_version: PrepVersion::new(1),
            },
            rows,
        )
        .unwrap();
        let bytes = looklab_samples::encode_patch_table(&patches).unwrap();
        let hash: [u8; 32] = Sha256::digest(&bytes).into();
        std::fs::write(fixture.config.blobs.join(db::hex(&hash)), bytes).unwrap();
        sqlx::query("INSERT INTO blobs (hash, ref_count) VALUES (?, 1)")
            .bind(hash.as_slice())
            .execute(&fixture.pool)
            .await
            .unwrap();
        let image = "00000000-0000-0000-0000-000000000011";
        sqlx::query("INSERT INTO contribution_images (id, contribution_id, samples_hash, n_samples, meta, status)
            VALUES (?, ?, ?, 24, ?, 'accepted')")
            .bind(image).bind(contribution).bind(hash.as_slice())
            .bind(serde_json::to_string(&metadata_at(0)).unwrap())
            .execute(&fixture.pool).await.unwrap();
        let after = build().await.unwrap();
        assert_eq!(
            before
                .images
                .iter()
                .map(|image| image.image.id)
                .collect::<Vec<_>>(),
            after
                .images
                .iter()
                .map(|image| image.image.id)
                .collect::<Vec<_>>()
        );
        assert!(after.charts.is_empty());
        let reason: String =
            sqlx::query_scalar("SELECT status_reason FROM contribution_images WHERE id = ?")
                .bind(image)
                .fetch_one(&fixture.pool)
                .await
                .unwrap();
        assert_eq!(reason, "chart_waiting_for_as_shot_illuminant");
    }

    #[tokio::test]
    async fn rollout_schedules_one_calibration_for_two_families_on_one_body() {
        let fixture = fixture().await;
        insert_in_scope_contribution(&fixture, &[0]).await;
        sqlx::query("INSERT INTO contributions
            (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, intent,
             body_id, firmware_version, sim_key, settings, status, created_at)
            SELECT '00000000-0000-0000-0000-000000000110', credential_id, batch_manifest_hash, session_token_hash, pow,
                   kind, intent, body_id, firmware_version, 'provia', settings, status, created_at
            FROM contributions")
            .execute(&fixture.pool).await.unwrap();
        scoped_work::dispatch(&fixture.pool, &fixture.config, &[], None)
            .await
            .unwrap();
        scoped_work::dispatch(&fixture.pool, &fixture.config, &[], None)
            .await
            .unwrap();
        let jobs: Vec<(String, String)> = sqlx::query_as(
            "SELECT kind, payload FROM jobs WHERE kind IN ('calibration_release', 'family_update')",
        )
        .fetch_all(&fixture.pool)
        .await
        .unwrap();
        assert_eq!(jobs.len(), 1);
        let JobPayload::CalibrationRelease(release) =
            JobPayload::decode(&JobKind::parse(&jobs[0].0), &jobs[0].1).unwrap()
        else {
            panic!("targets are queued only after the calibration commits");
        };
        assert_eq!(release.body, fixture.realization.body);
        assert_eq!(release.lane, looklab_schema::CalibrationLane::Seed);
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
            exposure_origin_sd: None,
            probes: ids
                .probes
                .iter()
                .enumerate()
                .map(|(index, probe)| looklab_fit::ProbeEstimate {
                    id_hint: index,
                    uncertainty_method: Default::default(),
                    calibration_covariance: Default::default(),
                    fit_covariance: Default::default(),
                    band_factor: Default::default(),
                    sampling_covariance: Default::default(),
                    post_covariance_state: Default::default(),
                    ucs: look.eval(probe.xyz),
                    covariance: [[0.0; 3]; 3],
                    prior_covariance: None,
                    sigma_de: 0.0,
                    post_ucs: look.eval(probe.xyz),
                    post_covariance: [[0.0; 3]; 3],
                    model_error: Default::default(),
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
    fn endpoint_document_records_final_look_lambdas_with_or_without_covariance() {
        use looklab_fit::hierarchical::{HeldOutEvidence, ProbeCovarianceAbsence};
        use looklab_model::Tone;
        use looklab_model::file::RegularizationStatus;

        let mut look = Look::colorimetric_spline().expect("Look");
        let Tone::Spline { c0, beta } = look.tone else {
            unreachable!();
        };
        look.tone = Tone::spline(c0 + 0.125, beta).expect("nonidentity tone");
        let mut family = FamilyParameters {
            target: FamilyTargetId {
                family: LookId::new("family-0").expect("family"),
                version: TargetVersion::new(1).expect("version"),
            },
            probes: all_supported_probes(&look),
            probe_covariance_absence: None,
            density: looklab_fit::Density {
                s_bins: 1,
                hue_bins: 1,
                c_bins: 1,
                counts: vec![1.0],
                total: 1.0,
                floor: 0.0,
            },
            clip_k: look.clip.k,
            output_space: looklab_model::output::REFERENCE_OUTPUT_PIN.space(),
            look,
            firmware: Vec::new(),
            provenance: Vec::new(),
            pool: Vec::new(),
            groups: Vec::new(),
            theta: Vec::new(),
            lambdas: StageLambdas {
                tone: 0.25,
                tint: 0.0,
                grl: 2.5,
                residual: 7.125,
                response_tone: 10.0,
                response_tint: 11.0,
                response_chroma: 12.0,
                response_hue: 13.0,
                response_lightness: 14.0,
                response_wb: 15.0,
            },
            held_out: HeldOutEvidence::Unavailable,
            holdout_measurements: Default::default(),
        };
        let slug = LookSlug::new("family-0").expect("slug");
        for absence in [None, Some(ProbeCovarianceAbsence::UncertifiedEndpoint)] {
            family.probe_covariance_absence = absence;
            if absence.is_some() {
                family.probes.probes.clear();
                family.probes.ids.clear();
                family.probes.supported_fraction = 0.0;
            }
            let (_, bytes) =
                look_document(&slug, 1, &family, "synthetic", &Provenance::empty(), None)
                    .expect("endpoint Look");
            let decoded = LookDocument::decode(&bytes).expect("read endpoint Look");
            let regularization = decoded.file.regularization;
            assert_eq!(regularization.status, Some(RegularizationStatus::Recorded));
            assert_eq!(regularization.lambda_t, 0.25);
            assert_eq!(regularization.lambda_n, 0.0);
            assert_eq!(regularization.lambda_grl, 2.5);
            assert_eq!(regularization.lambda_res, 7.125);
            assert_eq!(decoded.layers.as_ref(), Some(&family.look));
            assert_eq!(decoded.uncertainty.probe_cov.is_none(), absence.is_some());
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

        let candidate = candidate_estimates(
            &look,
            &probes,
            looklab_color::RgbSpace::Srgb,
            look.clip.k,
            None,
        );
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
    async fn arrivals_after_dispatch_observation_queue_a_successor() {
        let (_dir, pool, mut config) = pending_fixture().await;
        config.data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let body = UploadBodyId::new("fujifilm/x-t5").unwrap();
        let sim = looklab_schema::SimKey::new("classic_chrome").unwrap();
        let subject = |epoch| {
            SubjectKey::for_realization(&BodyRealizationId {
                body: body.clone(),
                epoch: ControlEpochId::new(epoch),
                native_sim: sim.clone(),
            })
        };
        let examined = subject(1);
        let unplanned = subject(99);
        let mut conn = pool.acquire().await.unwrap();
        for subject in [&examined, &unplanned] {
            model_store::note_evidence_arrival(&mut conn, subject, 0)
                .await
                .unwrap();
        }
        sqlx::query(&format!(
            "CREATE TRIGGER arrival_during_dispatch AFTER INSERT ON model_calibration_schedule
             BEGIN
               UPDATE model_pending_work SET generation = generation + 1
               WHERE subject_key IN ('{}', '{}');
             END",
            examined.as_str(),
            unplanned.as_str(),
        ))
        .execute(&mut *conn)
        .await
        .unwrap();
        drop(conn);

        scoped_work::dispatch(&pool, &config, std::slice::from_ref(&body), None)
            .await
            .unwrap();
        let pending: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT p.generation, MAX(COALESCE(c.generation, 0), COALESCE(d.generation, 0))
             FROM model_pending_work p LEFT JOIN model_pending_consumption c USING (subject_key)
             LEFT JOIN model_fit_dispatched d USING (subject_key)
             WHERE p.subject_key IN (?, ?)",
        )
        .bind(examined.as_str())
        .bind(unplanned.as_str())
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(pending, [(2, 1), (2, 1)]);
        assert!(enqueue_pending(&pool, &config, 1).await.unwrap().is_some());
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
        fit_row: ImageId,
        fit_samples: looklab_schema::FitSampleCounts,
        training_combination: looklab_schema::SettingCombination,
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
                uncertainty_method: Default::default(),
                calibration_covariance: Default::default(),
                fit_covariance: Default::default(),
                band_factor: Default::default(),
                sampling_covariance: Default::default(),
                post_covariance_state: Default::default(),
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
        stage: RealizationStage,
    ) -> NativeEvidence {
        use looklab_samples::{
            InputSpace, OutputSpace, PrepParamsHash, PrepVersion, PriorTransformVersion,
            SampleFlags, SampleHeader, SampleSet,
        };
        let space = looklab_color::RgbSpace::Srgb;
        let selected = native_probe_indices(look);
        let probes = looklab_model::probes::v1();
        let samples = |exposure_ev, capture: usize| {
            let gain = libm::pow(2.0, exposure_ev);
            let mut in_rgb = Vec::new();
            let mut out_rgb = Vec::new();
            for index in &selected {
                // Distinct captures of neighbouring scenes remain inside the
                // selected, supported cell, rather than reusing one sample blob.
                for sample in 0..2 {
                    let jitter = ((capture * 2 + sample) as f64 - 6.0) * 0.002;
                    let scene = probes.probes[*index].xyz.scale(libm::pow(2.0, jitter));
                    in_rgb.push([
                        (scene.x / gain) as f32,
                        (scene.y / gain) as f32,
                        (scene.z / gain) as f32,
                    ]);
                    out_rgb.push(native_render(look, scene, space, NATIVE_CLIP_K));
                }
            }
            let n = in_rgb.len();
            SampleSet::new(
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
            .expect("samples")
        };

        let default_settings = native_default_settings(epoch);
        let mut training_settings = default_settings.clone();
        if stage == RealizationStage::Recipe {
            // This controlled synthetic camera has zero color-control
            // response. A recipe row at +1 fits the same pinned rendering,
            // but the independently held reference setting is unseen.
            training_settings.set(
                looklab_schema::ControlKey::new("color").expect("control"),
                ControlValue::Step(1),
            );
        }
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
        let training_json = native_wire_settings(epoch, &training_settings);
        let nondefault_json = native_wire_settings(epoch, &nondefault_settings);

        let mut membership = EvidenceMembership::default();
        // The candidate's pinned exposure is supported by honest training
        // data even in the test with a contradictory, independently held
        // out capture population. None of those captures was fitted.
        let training = samples(NATIVE_PINNED_EXPOSURE_EV, 0);
        let fit_samples = looklab_schema::FitSampleCounts::pinned_look_domain(training.n(), 0);
        let fit_row = native_insert_image(
            pool,
            config,
            &training_json,
            if stage == RealizationStage::Recipe {
                "recipe"
            } else {
                "native"
            },
            &training,
            StoredEvidenceRole::Training,
            &mut membership,
        )
        .await;
        for capture in 1..=5 {
            native_insert_image(
                pool,
                config,
                &default_json,
                "native",
                &samples(observed_exposure_ev, capture),
                StoredEvidenceRole::Assessment,
                &mut membership,
            )
            .await;
        }
        native_insert_image(
            pool,
            config,
            &nondefault_json,
            "native",
            &samples(observed_exposure_ev, 6),
            StoredEvidenceRole::Assessment,
            &mut membership,
        )
        .await;
        membership.blobs.sort_by(|a, b| a.image.cmp(&b.image));
        membership.groups.sort_by(|a, b| a.group.cmp(&b.group));
        membership
            .roles
            .sort_by(|a, b| a.contribution.cmp(&b.contribution));
        NativeEvidence {
            membership,
            fit_row,
            fit_samples,
            training_combination: crate::assessment::setting_combination(&training_settings, epoch),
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
        settings: &str,
        intent: &str,
        samples: &looklab_samples::SampleSet,
        role: StoredEvidenceRole,
        membership: &mut EvidenceMembership,
    ) -> ImageId {
        // A separate effective contributor for every capture makes the
        // held-out identity genuinely disjoint from training.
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
             VALUES (?, ?, x'00', x'00', 'pow', 'library', NULL, ?, 'classic-chrome', ?, ?, 'classic_chrome', ?, 'pending', 0)",
        )
        .bind(contribution.as_str())
        .bind(credential.as_str())
        .bind(intent)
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
        membership.blobs.push(EvidenceBlob {
            image: ImageRef::new(image.clone()).expect("image reference"),
            samples_hash: Sha256Hex::from_bytes(hash),
            role,
        });
        membership.groups.push(model_store::EvidenceGroup {
            group: EvidenceGroupId::new(image.clone()).expect("group"),
            role,
        });
        membership.roles.push(model_store::EvidenceRoleAssignment {
            contribution: ContributionRef::new(contribution.as_str()).expect("contribution"),
            role,
        });
        ImageId::parse(&image).expect("fit image id")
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
            exposure_origin_sd: None,
            exposure_origin_set: None,
            gated_since_anchor: GatedUnion::default(),
            converged: true,
            gate: Some(gate_release(&TrustParams::default(), &GateInput::default())),
            approximation_p95: None,
            target: ReleaseTarget::Fitted,
            held_out_refit: HeldOutRefit::Unflagged,
            holdout_measurements: None,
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
                        realization: realization.clone(),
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
        let evidence = native_evidence(
            &pool,
            &config,
            epoch,
            &observed_look,
            observed_exposure_ev,
            stage,
        )
        .await;
        let dependencies: Vec<_> = evidence
            .membership
            .blobs
            .iter()
            .map(|blob| {
                DependencyRef::required(DependencyKind::Image, DependencyTarget::image(&blob.image))
            })
            .chain(evidence.membership.roles.iter().map(|role| {
                DependencyRef::required(
                    DependencyKind::Contribution,
                    DependencyTarget::contribution(&role.contribution),
                )
            }))
            .collect();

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
            RealizationEstimator::Conditional,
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
            None,
            StoredFitState {
                firmware: &firmware,
                firmware_reference: None,
                local_firmware: None,
                profiled_log_sigma: &BTreeMap::new(),
                fit_rows: std::slice::from_ref(&evidence.fit_row),
                response_coefficients: &[],
                pooled_cap: false,
                recipe_local_modes: None,
                capture_nuisances: &[],
                native_not_fitted: None,
            },
            &evidence.membership,
            &dependencies,
            NATIVE_CLIP_K,
            &[],
            None,
            evidence.fit_samples,
            0,
        )
        .await
        .expect("realization revision");
        let candidate = looklab_schema::BodyRealizationVersionId {
            realization: realization.clone(),
            version,
            target: target.clone(),
        };
        let stored = model_store::realization_revision(
            &mut conn,
            &looklab_schema::RealizationRevisionId::for_version(&candidate),
        )
        .await
        .expect("read revision")
        .expect("persisted revision");
        assert_eq!(stored.fit_sample_counts, Some(evidence.fit_samples));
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
        assert_ne!(evidence.training_combination, evidence.default_combination);
        assert_eq!(report.capability, QualificationCapability::ControlsMatching);
        assert_eq!(
            report.outcome,
            AssessmentOutcome::InsufficientEvidence,
            "limitations: {:?}; evidence requests: {:?}",
            report.limitations,
            report.evidence_requests,
        );
        assert!(
            report
                .evidence_requests
                .iter()
                .all(|request| { request.kind != EvidenceRequestKind::MissingIndependentCaptures }),
            "{:?}",
            report.evidence_requests
        );
        assert!(
            report.evidence_requests.iter().any(|request| {
                request.kind == EvidenceRequestKind::MissingSettings
                    && request.detail.contains("non-default settings recovery")
            }),
            "{:?}",
            report.evidence_requests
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
                .unwrap_or_else(|| panic!(
                    "missing reference error: {:?}",
                    report.evidence_requests
                ))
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
            context: None,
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
            sigma_bound_skips: Vec::new(),
            single_version_sigma_bounds: Vec::new(),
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
            partly_clipped_coverage_changes: Vec::new(),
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
            exposure_origin_sd: None,
            exposure_origin_set: None,
            gated_since_anchor: GatedUnion::default(),
            converged: true,
            gate: Some(gate()),
            approximation_p95: None,
            target: ReleaseTarget::Fitted,
            held_out_refit: HeldOutRefit::Unflagged,
            holdout_measurements: None,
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
            None,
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
            charts: Default::default(),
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
            consistency_snapshot: None,
        }
    }

    #[tokio::test]
    async fn capture_identity_across_rerenders_preserves_reserved_training_boundary() {
        let fixture = fixture().await;
        let id = credential_row(&fixture, "seeder", "holdout").await;
        let mut credential = load_credential(&fixture, &id).await;
        credential.trust =
            looklab_trust::CredentialId::from_u128(0x00000000000040008000000000000002);
        let dataset = synth_dataset(&SynthConfig {
            images: 1,
            samples_per_image: 24,
            ..SynthConfig::default()
        });
        let make_render = |id, group: Option<[u8; 16]>, month| {
            let source = &dataset.images[0].samples;
            let mut header = source.header().clone();
            header.rerender_group = group.map(looklab_upload::RerenderGroupId::new);
            let mut image = pool_image(
                ImageSpec {
                    image: id,
                    credential: credential.clone(),
                    intent: ContributionIntent::Native,
                    physical_wb: Some(WbModeKey::new("Daylight").unwrap()),
                    exposure: ExposureModeId(0),
                    outcome: None,
                    serial_hmac: None,
                    samples: SampleSet::new(
                        header,
                        source.in_rgb().to_vec(),
                        source.out_rgb().to_vec(),
                        source.density_w().to_vec(),
                        source.flags().to_vec(),
                    )
                    .unwrap(),
                },
                &fixture.body,
                &fixture.realization,
                1,
            );
            image.image.meta_json =
                format!(r#"{{"capture_month":{{"year":2024,"month":{month}}}}}"#);
            image
        };
        let first = make_render("00000000-0000-4000-8000-000000000021", Some([1; 16]), 1);
        let second = make_render("00000000-0000-4000-8000-000000000022", Some([2; 16]), 1);
        let singleton = make_render("00000000-0000-4000-8000-000000000023", None, 1);
        let training = make_render("00000000-0000-4000-8000-000000000024", None, 3);
        let mut rerender = first.clone();
        let captures: BTreeSet<_> = [
            "provia",
            "velvia",
            "astia",
            "classic_chrome",
            "pro_neg_hi",
            "pro_neg_std",
            "classic_neg",
            "eterna",
            "acros",
        ]
        .into_iter()
        .enumerate()
        .map(|(index, sim)| {
            rerender.image.id =
                ImageId::parse(&format!("00000000-0000-4000-8000-{:012x}", 100 + index)).unwrap();
            rerender.contribution.id =
                ContributionId::try_from(format!("00000000-0000-4000-9000-{:012x}", 100 + index))
                    .unwrap();
            rerender.image.contribution = rerender.contribution.id.clone();
            rerender.contribution.sim_key = sim.to_owned();
            rerender.capture_id()
        })
        .collect();
        assert_eq!(captures, BTreeSet::from([first.capture_id()]));
        assert_ne!(first.capture_id(), second.capture_id());
        assert_ne!(singleton.capture_id(), training.capture_id());
        rerender.credential.id =
            looklab_server::CredentialId::try_from("00000000-0000-4000-a000-000000000001").unwrap();
        rerender.contribution.credential = rerender.credential.id.clone();
        assert_ne!(first.capture_id(), rerender.capture_id());
        let identity = crate::pool::HoldoutIdentity::default();
        let mut pool = pool(
            &fixture,
            &fixture.body,
            &fixture.realization,
            vec![first, second, singleton],
        );
        let single_unit = scoped_work::reserved_partition(&pool, &identity).unwrap();
        assert!(
            training_pool(&pool, &single_unit)
                .unwrap()
                .images
                .is_empty()
        );
        assert!(
            membership(&pool, &single_unit)
                .unwrap()
                .blobs
                .iter()
                .all(|row| row.role == StoredEvidenceRole::Excluded)
        );

        let training_id = training.image.id;
        pool.images.push(training);
        let partitions = BTreeMap::from([(
            (pool.body.clone(), pool.realization.clone()),
            scoped_work::reserved_partition(&pool, &identity).unwrap(),
        )]);
        let inventory = native_holdout_inventory([&pool], &identity, &partitions).unwrap();
        assert_eq!(inventory.units, 2);
        assert_eq!(inventory.reserved_captures[&pool.body], 3);
        let partition = &partitions[&(pool.body.clone(), pool.realization.clone())];
        let selected = training_pool(&pool, partition).unwrap();
        assert_eq!(
            selected
                .images
                .iter()
                .map(|image| image.image.id)
                .collect::<Vec<_>>(),
            [training_id]
        );
        let evidence = membership(&pool, partition).unwrap();
        assert_eq!(
            evidence
                .blobs
                .iter()
                .filter(|row| row.role == StoredEvidenceRole::Assessment)
                .count(),
            3
        );
        let member = ScopeMember {
            body: fixture.body.clone(),
            realization: fixture.realization.clone(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let plan = FamilyPlan {
            family: fixture.family.clone(),
            family_id: fixture.family_id.clone(),
            head: None,
            kind: PlanKind::Seed,
            members: vec![member.clone()],
            nonmembers: Vec::new(),
            missing: Vec::new(),
            cohort_report: None,
        };
        let fingerprint = |pool: &LookPool| {
            standalone_family_fingerprint(
                &plan,
                &[(member.clone(), pool.clone())],
                std::slice::from_ref(&selected),
                &RootData::default(),
                &ConsistencyScores::default(),
                &FitOptions::default(),
                &identity,
            )
            .unwrap()
        };
        let original = fingerprint(&pool);
        pool.images[0].image.samples_hash[0] ^= 1;
        assert_ne!(
            fingerprint(&pool),
            original,
            "reserved evidence must invalidate the family publication cache"
        );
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
            holdout: BTreeMap::new(),
        }
    }

    fn weighted_image(
        image: &str,
        body: &UploadBodyId,
        look_weight: f64,
        body_weight: f64,
        duplicates: usize,
        outcome: Option<ImageOutcome>,
    ) -> WeightedImage {
        WeightedImage {
            image: ImageId::parse(image).expect("image id"),
            body: body.clone(),
            look_weight,
            body_weight,
            per_region: BTreeMap::from([(
                Region::new(0, 0).expect("region"),
                look_weight.max(1.0),
            )]),
            duplicates,
            published_duplicates: duplicates,
            published_per_region: BTreeMap::from([(
                Region::new(0, 0).expect("region"),
                body_weight,
            )]),
            native_pooled_cap: false,
            published_pooled_cap: false,
            outcome,
        }
    }

    #[tokio::test]
    async fn missing_white_balance_does_not_change_capped_weights() {
        let fixture = fixture().await;
        let trusted = credential_row(&fixture, "seeder", "trusted-wb").await;
        let unknown = credential_row(&fixture, "seeder", "unknown-wb").await;
        let new = credential_row(&fixture, "new", "new-wb").await;
        for credential in [&trusted, &unknown] {
            grant_unrestricted_seeder(&fixture, credential).await;
        }
        let samples = synth_dataset(&SynthConfig {
            images: 1,
            samples_per_image: 24,
            ..SynthConfig::default()
        });
        let daylight = WbModeKey::new("Daylight").expect("WB mode");
        let make_image = |id, credential, wb| {
            let mut image = pool_image(
                ImageSpec {
                    image: id,
                    credential,
                    intent: ContributionIntent::Native,
                    physical_wb: wb,
                    exposure: ExposureModeId(0),
                    outcome: None,
                    serial_hmac: None,
                    samples: (*samples.images[0].samples).clone(),
                },
                &fixture.body,
                &fixture.realization,
                1,
            );
            image.axes = vec![(0.0, 15.0, 0.2)].into();
            image
        };
        let trusted = make_image(
            "00000000-0000-4000-8000-000000000021",
            load_credential(&fixture, &trusted).await,
            Some(daylight.clone()),
        );
        let unknown_credential = load_credential(&fixture, &unknown).await;
        let unknown_id = "00000000-0000-4000-8000-000000000022";
        let mut new = make_image(
            "00000000-0000-4000-8000-000000000023",
            load_credential(&fixture, &new).await,
            Some(daylight.clone()),
        );
        new.contribution.kind = looklab_upload::ContributionKind::Chart;
        let member = ScopeMember {
            body: fixture.body.clone(),
            realization: fixture.realization.clone(),
            scope: EvidenceScope::Experimental,
            admission: None,
        };
        let params = TrustParams::default();
        let weight = |images| {
            let mut pools = [(
                member.clone(),
                pool(&fixture, &fixture.body, &fixture.realization, images),
            )];
            admit_calibration_pools(&mut pools).expect("calibration admission");
            weights::weigh(
                &pools[0].1,
                &params,
                &weights::RootWeights::default(),
                &ConsistencyScores::default(),
            )
            .expect("weights")
        };
        let baseline = weight(vec![trusted.clone(), new.clone()]);
        let without_wb = weight(vec![
            trusted.clone(),
            new.clone(),
            make_image(unknown_id, unknown_credential.clone(), None),
        ]);
        let with_wb = weight(vec![
            trusted,
            new.clone(),
            make_image(unknown_id, unknown_credential, Some(daylight)),
        ]);
        let current = baseline.get(&new.image.id).expect("new-tier evidence");
        let unchanged = without_wb.get(&new.image.id).expect("new-tier evidence");
        let changed = with_wb.get(&new.image.id).expect("new-tier evidence");
        let native_total: f64 = baseline.images.iter().map(|row| row.look_weight).sum();
        assert!(current.look_weight > 0.0);
        assert!((current.look_weight - params.new_group_cap * native_total).abs() < 1e-12);
        assert_eq!(
            unchanged.look_weight.to_bits(),
            current.look_weight.to_bits()
        );
        assert_eq!(
            unchanged.body_weight.to_bits(),
            current.body_weight.to_bits()
        );
        assert!(changed.look_weight > current.look_weight);
        assert!(changed.body_weight > current.body_weight);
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
        let mut members = vec![
            (member.clone(), first_pool.clone()),
            (second_member, second_pool.clone()),
        ];
        let weighted = WeightedFamily {
            images: vec![
                weighted_image(IMAGES[0], &fixture.body, 2.0, 1.0, 2, None),
                weighted_image(IMAGES[1], &fixture.body, 1.0, 0.5, 1, None),
                weighted_image(
                    IMAGES[2],
                    &fixture.body,
                    0.75,
                    0.25,
                    3,
                    Some(ImageOutcome::DownWeighted),
                ),
                weighted_image(IMAGES[3], &fixture.body, 5.0, 5.0, 1, None),
                weighted_image(IMAGES[4], &fixture.body, 4.0, 4.0, 1, None),
                weighted_image(IMAGES[5], &fixture.body, 0.0, 0.5, 1, None),
                weighted_image(IMAGES[6], &second_body, 9.0, 9.0, 1, None),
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
        let modes = admit_calibration_pools(&mut members).expect("calibration admission");
        let BuiltBodies {
            bodies, admitted, ..
        } = build_bodies(
            &members,
            &weighted,
            &contributors,
            &targets,
            &partitions,
            &modes,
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
            uncertainty_method: Default::default(),
            calibration_covariance: Default::default(),
            fit_covariance: Default::default(),
            band_factor: Default::default(),
            sampling_covariance: Default::default(),
            post_covariance_state: Default::default(),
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
        component_for_space(modes, looklab_color::RgbSpace::Srgb)
    }

    fn component_for_space(modes: &BodyModes, space: looklab_color::RgbSpace) -> HierInput {
        let data = multi_body(&MultiBodyConfig {
            seed: 0x51e2_0031,
            bodies: 2,
            images_per_body: 2,
            samples_per_image: 150,
            look_families: 1,
            exposure_modes: 1,
            wb_modes: 1,
            space,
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
            input_fingerprint: None,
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
    fn an_uncertified_camera_fit_has_no_document_covariance() {
        let modes = mode_maps(&[&schema(false).epochs[0]], &physical());
        let input = component(&modes);
        let options = reduced_options(Vec::new());
        let fit = fit_hierarchical(&input, &options).expect("camera fit");
        let family = &fit.families[0];
        assert_eq!(
            family.probe_covariance_absence,
            Some(looklab_fit::hierarchical::ProbeCovarianceAbsence::UncertifiedEndpoint)
        );
        let (_, bytes) = look_document(
            &LookSlug::new("family-0").expect("slug"),
            1,
            family,
            "synthetic",
            &Provenance::empty(),
            None,
        )
        .expect("diagnostic Look");
        let document = LookDocument::decode(&bytes).expect("read diagnostic Look");
        assert!(document.uncertainty.probe_cov.is_none());
        assert!(document.uncertainty.probe_cov_post.is_none());
        assert!(document.uncertainty.support.is_none());
    }

    #[test]
    fn a_refit_after_publication_restarts_the_same_estimation() {
        use looklab_color::ucs::{UcsSpace, ucs_to_jmh};
        use looklab_model::clip::soft_clip;
        use looklab_model::solve::reference_model;
        use looklab_samples::{SampleFlags, SampleSet};

        let space = looklab_color::RgbSpace::AdobeRgb;
        let clip = 0.058;
        let look = Look::colorimetric();
        let mut input = multi_body(&MultiBodyConfig {
            seed: 0xea53_2452,
            bodies: 2,
            images_per_body: 2,
            samples_per_image: 16,
            look_families: 1,
            exposure_modes: 1,
            wb_modes: 1,
            space,
            ..MultiBodyConfig::default()
        })
        .body_data();
        for body in &mut input.bodies {
            for tag in &mut body.realizations[0].images {
                let image = &mut tag.image;
                let samples = &image.samples;
                let output = samples
                    .in_rgb()
                    .iter()
                    .map(|rgb| {
                        let xyz = image.transform.mul_vec(rgb.map(f64::from));
                        let ucs = look.eval(looklab_color::Xyz::from_array(xyz));
                        let xyz = reference_model().jmh_to_xyz(ucs_to_jmh(ucs, UcsSpace::Ucs));
                        space
                            .xyz_to_rgb_linear(xyz)
                            .to_array()
                            .map(|value| soft_clip(value, clip) as f32)
                    })
                    .collect();
                image.samples = SampleSet::new(
                    samples.header().clone(),
                    samples.in_rgb().to_vec(),
                    output,
                    samples.density_w().to_vec(),
                    vec![SampleFlags::NONE; samples.n()],
                )
                .expect("synthetic rendering")
                .into();
                image.exposure_hint = 0.0;
            }
        }
        let mut options = reduced_options(Vec::new());
        options.fit.max_samples_per_image = 16;
        options.fit.hessian_samples = 32;
        options.fit.max_sweeps = 44;
        options.fit.fit_residual = false;
        options.fit.run_gcv = false;
        options.fit.n_eff = 80.0;
        options.fit.clip_prior = (clip, 0.003);
        options.fit.capture_wb_prior_sd = looklab_fit::CaptureWbPriorSd(0.006);
        options.fit.body_wb_prior_sd = looklab_fit::BodyWbPriorSd(0.006);
        options.fit.exposure_prior_sd = 0.035;
        options.fit.exposure_mode_prior_sd = 0.4;
        let target = input.families[0].target.clone();
        let NativeAttempt::Certified(calibration) =
            looklab_fit::fit_calibration_release(&input, &options).expect("calibration")
        else {
            panic!("calibration did not certify");
        };
        let fit = |input: &HierInput| {
            let NativeAttempt::Certified(fit) =
                fit_family_update(input, &options, &calibration.pin).expect("family update")
            else {
                panic!("family update did not certify");
            };
            fit.fit
        };
        let first = fit(&input);

        let published = &first.families[0];
        let reference = first
            .state
            .realizations
            .iter()
            .find(|realization| {
                realization.id.body.as_str() == first.components[0].designated.as_str()
            })
            .expect("reference realization");
        let reference_clip = looklab_model::output::REFERENCE_CLIP_K;
        assert_eq!(published.clip_k, reference_clip);
        assert_eq!(
            published.output_space,
            looklab_model::output::REFERENCE_OUTPUT_PIN.space()
        );
        assert_ne!(reference.state.clip_k, reference_clip);
        let mut previous = previous_release();
        let (document, bytes) = look_document(
            &LookSlug::new("family-0").expect("slug"),
            1,
            published,
            "synthetic",
            &Provenance::empty(),
            None,
        )
        .expect("publish Look");
        previous.look = LookDocument::decode(&bytes)
            .expect("read published Look")
            .layers
            .expect("Look layers");
        assert_eq!(
            previous.look,
            document.layers.expect("published Look layers")
        );
        assert_eq!(previous.look.clip.k, reference_clip);
        assert_eq!(document.file.output_clip.k, reference_clip);
        previous.record.clip_k = published.clip_k;
        previous.record.output_space = published.output_space;
        previous.record.probes = stored_probes(&published.look, &published.probes);
        previous.record = serde_json::from_slice(
            &serde_json::to_vec(&previous.record).expect("publish release record"),
        )
        .expect("read release record");
        assert_eq!(previous.record.clip_k, reference_clip);
        input.families[0] = free_family(target, Some(&previous.record));
        let refit = fit(&input);
        let candidate = candidate_estimates(
            &refit.families[0].look,
            &refit.families[0].probes,
            refit.families[0].output_space,
            refit.families[0].clip_k,
            None,
        );
        let stored = stored_estimates(&previous.look, &previous.record, 0.0, reference_clip)
            .expect("published estimates");
        let mut compared = 0;
        for (candidate, stored) in candidate.probes.iter().zip(&stored.probes) {
            assert_eq!(candidate.id, stored.id);
            if stored.post_clip.iter().all(|value| value.is_finite()) {
                assert_eq!(
                    candidate.post_clip,
                    stored.post_clip,
                    "{}",
                    candidate.id.as_str()
                );
                compared += 1;
            }
        }
        assert!(compared > 0);
        assert_eq!(refit.families[0].clip_k, previous.record.clip_k);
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
                uncertainty_method: Default::default(),
                calibration_covariance: Default::default(),
                fit_covariance: Default::default(),
                band_factor: Default::default(),
                sampling_covariance: Default::default(),
                post_covariance_state: Default::default(),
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
                exposure_origin_sd: None,
                exposure_origin_set: None,
                gated_since_anchor: GatedUnion::default(),
                converged: true,
                gate: None,
                approximation_p95: None,
                target: ReleaseTarget::Fitted,
                held_out_refit: HeldOutRefit::Unflagged,
                holdout_measurements: None,
                gauge_designation: None,
                provenance: ProvenanceSummary::default(),
                created_at: 0,
            },
            document: Vec::new(),
        }
    }

    #[test]
    fn a_reference_clip_change_is_not_look_drift() {
        let previous = previous_release();
        let reference_clip = looklab_model::output::REFERENCE_CLIP_K;
        assert_ne!(previous.record.clip_k, reference_clip);
        let old = stored_estimates(
            &previous.look,
            &previous.record,
            0.0,
            previous.record.clip_k,
        )
        .expect("historical rendering");
        let mut next = previous_release();
        next.record.clip_k = reference_clip;
        let candidate = stored_estimates(&next.look, &next.record, 0.0, reference_clip)
            .expect("candidate rendering");
        assert!(
            candidate
                .probes
                .iter()
                .zip(&old.probes)
                .any(|(candidate, old)| {
                    candidate.post_clip.iter().all(|value| value.is_finite())
                        && candidate.post_clip != old.post_clip
                })
        );
        let reference = stored_estimates(&previous.look, &previous.record, 0.0, reference_clip)
            .expect("previous in the common reference encoding");
        let gate = gate_release(
            &TrustParams::default(),
            &GateInput {
                candidate,
                previous: reference.clone(),
                anchor: reference,
                root_observations: Vec::new(),
                gated_since_anchor: GatedUnion::default(),
            },
        );
        assert!(gate.passed, "{:?}", gate.violations);
        assert_eq!(gate.drift_previous.p95_ratio, 0.0);
        assert_eq!(gate.drift_anchor.p95_ratio, 0.0);
        assert!(gate.drift_previous.over_ceiling.is_empty());
        assert!(gate.drift_anchor.over_ceiling.is_empty());
    }

    /// The previous release's estimates and root observations on ten of its finite probes.
    fn reanchor_inputs() -> (TargetSnapshot, VersionProbes, Vec<RootObservation>) {
        let previous = previous_release();
        let candidate = stored_estimates(
            &previous.look,
            &previous.record,
            0.0,
            looklab_model::output::REFERENCE_CLIP_K,
        )
        .expect("estimates");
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

    #[tokio::test]
    async fn a_reanchor_release_passes_when_only_unrooted_colour_moves() {
        let dir = tempfile::tempdir().unwrap();
        let db = looklab_server::open_database(&dir.path().join("looklab.sqlite3"))
            .await
            .unwrap();
        let (mut previous, mut candidate, roots) = reanchor_inputs();
        shifted(&mut candidate, &roots, false, 3.0);
        let mut original = designation(&UploadBodyId::new("fujifilm/x-t4").unwrap(), "Custom");
        original.id = "43".parse().unwrap();
        previous.record.gauge_designation = Some(GaugeDesignationUse {
            designation: original.id,
            reanchor: Some(GaugeReanchor {
                reference: original.reference.clone(),
                previous_reference: None,
                previous_version: previous.record.version - 1,
                delta_xi: 0.0,
            }),
        });
        let original_use = previous.record.gauge_designation.clone();
        let families: BTreeSet<_> = [
            "astia",
            "classic-chrome",
            "classic-negative",
            "eterna",
            "eterna-bleach-bypass",
            "pro-neg-hi",
            "pro-neg-std",
            "provia",
            "velvia",
        ]
        .into_iter()
        .map(|family| LookSlug::new(family).unwrap())
        .collect();
        let mut migration = original.clone();
        migration.id = "66".parse().unwrap();
        migration.families = Some(families.clone());
        for family in &families {
            assert!(
                reanchor_pending(
                    &db,
                    Some(&migration),
                    std::slice::from_ref(&original),
                    family,
                    Some(&previous)
                )
                .await
                .unwrap()
            );
        }
        let chrome = LookSlug::new("classic-chrome").unwrap();
        let provia = LookSlug::new("provia").unwrap();
        let mut designation = migration.clone();
        designation.id = "68".parse().unwrap();
        designation.families.as_mut().unwrap().remove(&provia);
        let mut widened = migration.clone();
        widened.id = "69".parse().unwrap();
        widened.supersedes = Some(designation.id);
        let history = [original, migration, designation.clone(), widened.clone()];
        for family in &families {
            assert!(
                reanchor_pending(&db, Some(&widened), &history, family, Some(&previous))
                    .await
                    .unwrap()
            );
        }
        assert!(
            !reanchor_pending(&db, Some(&designation), &history, &provia, Some(&previous))
                .await
                .unwrap()
        );
        let params = TrustParams::default();
        let (gate, published_gated, gauge) = reanchor_release(
            &params,
            &designation,
            None,
            &previous,
            &candidate,
            roots.clone(),
            0.0,
            None,
        )
        .expect("gate");
        assert!(gate.passed, "{:?}", gate.violations);
        assert_eq!(gate.kind, GateKind::ReAnchor);
        assert!(!gate.drift_previous.pass);
        assert!(!gate.drift_previous.over_ceiling.is_empty());
        assert!(gate.violations.is_empty());
        assert_eq!(published_gated, GatedUnion::at_anchor(&candidate));
        assert_eq!(gauge.designation, designation.id);
        assert_eq!(
            gauge
                .reanchor
                .as_ref()
                .map(|reanchor| reanchor.previous_version),
            Some(4)
        );
        previous.record.gauge_designation = Some(gauge);
        sqlx::query("INSERT INTO audit_log (type, payload, ts) VALUES ('re_anchor', ?, 1)")
            .bind(
                serde_json::json!({
                    "event": "re_anchor",
                    "look": chrome,
                    "version": 5,
                    "gauge_designation": designation.id,
                })
                .to_string(),
            )
            .execute(&db)
            .await
            .unwrap();
        assert!(
            !reanchor_pending(&db, Some(&widened), &history, &chrome, Some(&previous))
                .await
                .unwrap()
        );
        assert!(
            reanchor_pending(&db, Some(&widened), &history, &provia, Some(&previous))
                .await
                .unwrap()
        );
        previous.record.gauge_designation = original_use;
        assert!(
            !reanchor_pending(&db, Some(&widened), &history, &chrome, Some(&previous))
                .await
                .unwrap()
        );
        let ordinary = gate_release(
            &params,
            &GateInput {
                candidate: candidate.clone(),
                previous: stored_estimates(
                    &previous.look,
                    &previous.record,
                    0.0,
                    looklab_model::output::REFERENCE_CLIP_K,
                )
                .expect("estimates"),
                anchor: stored_estimates(
                    &previous.look,
                    &previous.record,
                    0.0,
                    looklab_model::output::REFERENCE_CLIP_K,
                )
                .expect("estimates"),
                root_observations: roots,
                gated_since_anchor: GatedUnion::default(),
            },
        );
        assert!(!ordinary.passed);
        assert_eq!(ordinary.kind, GateKind::Release);
        assert!(!ordinary.violations.is_empty());
        assert!(!ordinary.drift_previous.over_ceiling.is_empty());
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
            None,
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
