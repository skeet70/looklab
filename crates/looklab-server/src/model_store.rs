// SPDX-License-Identifier: AGPL-3.0-or-later
//! Scoped model qualification persistence (docs/03 §1; docs/05 §8).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use looklab_schema::{
    Applicability, ArtifactBinding, ArtifactRole, ArtifactVisibility, AssessmentOutcome, BodyId,
    BodyRealizationId, BodyStatePins, BodyStateRecord, BodyStateStage, BodyStateVersion,
    CalibrationLane, CalibrationVersionId, CandidateSafety, CellId, CohortAdmissionRequest,
    CohortBasis, CohortMember, CohortRevision, CohortRole, ContributionRef, ControlEpochId,
    ControlSchema, DependencyGeneration, DependencyKind, DependencyRef, DependencyTarget,
    EligibilitySnapshotId, EnginePrerequisite, EnginePrerequisiteId, EvidenceRequest,
    EvidenceRequestKind, FamilyHead, FamilyTargetId, ImageRef, InvalidationReason, LegacyScope,
    LegacyScopeKind, LegacyScopeReason, LegacyTarget, LookId, MatchBundleRevision,
    MatchBundleRevisionId, ModelReport, ModelReportId, ModelSubject, ModelVersionId,
    ModelVersionKind, PendingGeneration, ProbeSetId, ProjectionUse, PublishedTargetId,
    QualificationCapability, QualificationValueError, RealizationRevisionId, RealizationStatus,
    RealizationVersion, ReportScope, ReportValidationError, SafetyCheck, ScopeKey, Sha256Hex,
    SimKey, SourceRef, SubjectKey, SupportedMask, TargetBasis, TargetEligibility,
    TargetEligibilityReason, TargetEligibilityStatus, TargetVersion,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{Row, Sqlite, SqliteConnection, SqlitePool, Transaction};

use crate::ids::{JobId, LookVersionId};

mod calibration;
mod holdout;
pub use calibration::*;
use calibration::{
    body_realization_subjects, calibration_allows_new_selection, expedite_calibration,
    parse_calibration_id, record_deferred_calibration_repair, report_independent_of_calibration,
    retained_calibration_evidence, unusable_calibration_input,
};
pub use holdout::{HoldoutIdentity, HoldoutUnit};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database: {0}")]
    Database(#[from] sqlx::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("qualification value: {0}")]
    Value(#[from] QualificationValueError),
    #[error("report: {0}")]
    Report(#[from] ReportValidationError),
    #[error("unknown family target {0:?}")]
    UnknownFamilyTarget(FamilyTargetId),
    #[error("unknown published target {0:?}")]
    UnknownPublishedTarget(PublishedTargetId),
    #[error("unknown body state {body}@{version:?}")]
    UnknownBodyState {
        body: BodyId,
        version: BodyStateVersion,
    },
    #[error("schema body {schema} does not match {body}")]
    SchemaBodyMismatch { schema: BodyId, body: BodyId },
    #[error("{body} has no control epoch {epoch}")]
    UnknownEpoch { body: BodyId, epoch: u32 },
    #[error("{body} epoch {epoch} has no native sim {sim}")]
    UnknownNativeSim {
        body: BodyId,
        epoch: u32,
        sim: SimKey,
    },
    #[error("dependency {dependency:?} has no generation row")]
    UnregisteredDependency { dependency: DependencyRef },
    #[error("dependency {dependency:?} is revoked")]
    RevokedDependency { dependency: DependencyRef },
    #[error("dependency {dependency:?} changed after the pre-fit snapshot")]
    StaleDependency { dependency: DependencyRef },
    #[error("unknown model subject {0}")]
    UnknownSubject(SubjectKey),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("numerical sources are not the active implementation")]
    SupersededSources,
}

pub type Result<T, E = StoreError> = std::result::Result<T, E>;

pub async fn begin_immediate(pool: &SqlitePool) -> Result<Transaction<'_, Sqlite>> {
    Ok(pool.begin_with("BEGIN IMMEDIATE").await?)
}

fn look_id(value: &str) -> Result<LookId> {
    LookId::new(value).map_err(|error| StoreError::InvalidInput(error.to_string()))
}

fn body_id(value: &str) -> Result<BodyId> {
    BodyId::new(value).map_err(|error| StoreError::InvalidInput(error.to_string()))
}

fn report_id(value: &str) -> Result<ModelReportId> {
    ModelReportId::parse(value).map_err(|error| StoreError::InvalidInput(error.to_string()))
}

fn parse_subject(value: &str) -> Result<ModelSubject> {
    Ok(SubjectKey::new(value)?
        .parse()
        .map_err(QualificationValueError::from)?)
}

fn stored_subject(value: &str) -> Result<(SubjectKey, ModelSubject)> {
    let key = SubjectKey::new(value)?;
    let subject = key.parse().map_err(QualificationValueError::from)?;
    Ok((key, subject))
}

/// A serialized resumable fit checkpoint, opaque to storage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FitCheckpoint(String);

impl FitCheckpoint {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Default)]
pub struct FitAttempt {
    pub states: BTreeMap<String, FitCheckpoint>,
    pub consecutive: u32,
    pub started_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitHoldStatus {
    Pending,
    Resolved,
}

impl FitHoldStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Resolved => "resolved",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NumericalBlocker {
    Calibration,
    Family,
}

impl NumericalBlocker {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Calibration => "calibration",
            Self::Family => "family",
        }
    }

    pub const fn from_db(kind: &str) -> Option<Self> {
        match kind.as_bytes() {
            b"calibration" => Some(Self::Calibration),
            b"family" => Some(Self::Family),
            _ => None,
        }
    }

    pub const fn message(self) -> &'static str {
        match self {
            Self::Calibration => {
                "Camera calibration could not make further progress with the available evidence."
            }
            Self::Family => {
                "The shared Look fit could not make further progress with the available evidence."
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EvidenceGroupId(String);

impl EvidenceGroupId {
    /// # Errors
    /// Empty, whitespace-bearing or over-long text.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty() || value.len() > 256 || value.chars().any(char::is_whitespace) {
            return Err(StoreError::InvalidInput(
                "evidence group ids are non-empty single tokens".to_owned(),
            ));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceRole {
    Training,
    Assessment,
    Excluded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceBlob {
    pub image: ImageRef,
    pub samples_hash: Sha256Hex,
    pub role: EvidenceRole,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceGroup {
    pub group: EvidenceGroupId,
    pub role: EvidenceRole,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRoleAssignment {
    pub contribution: ContributionRef,
    pub role: EvidenceRole,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceMembership {
    pub blobs: Vec<EvidenceBlob>,
    pub groups: Vec<EvidenceGroup>,
    pub roles: Vec<EvidenceRoleAssignment>,
    #[serde(default)]
    pub evaluated_images: Vec<ImageRef>,
    #[serde(default)]
    pub evaluated_contributions: Vec<ContributionRef>,
}

impl EvidenceMembership {
    pub fn digest(&self) -> Sha256Hex {
        let bytes =
            serde_json::to_vec(self).expect("evidence membership has no unserializable value");
        Sha256Hex::from_bytes(Sha256::digest(bytes).into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticVerdict {
    Accepted,
    DownWeighted,
    Quarantined,
}

impl DiagnosticVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::DownWeighted => "down_weighted",
            Self::Quarantined => "quarantined",
        }
    }

    /// # Errors
    /// A value outside the closed set.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "accepted" => Ok(Self::Accepted),
            "down_weighted" => Ok(Self::DownWeighted),
            "quarantined" => Ok(Self::Quarantined),
            other => Err(StoreError::InvalidInput(format!(
                "unknown diagnostic verdict `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticWeightComponents {
    pub look: f64,
    pub body: f64,
    pub contributor: looklab_schema::ContributorRef,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticImageStats {
    pub image: ImageRef,
    pub rms_de: f64,
    pub z: f64,
    pub verdict: DiagnosticVerdict,
    pub reason: Option<String>,
    pub weight_components: DiagnosticWeightComponents,
}

/// Qualified pool-weight input; never read from the diagnostic or global namespaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualifiedImageStats {
    pub image: ImageRef,
    pub rms_de: f64,
    pub z: f64,
    pub verdict: DiagnosticVerdict,
    pub reason: Option<String>,
    pub weight_components: DiagnosticWeightComponents,
}

pub struct QualifiedImageWrite<'a> {
    pub subject: &'a SubjectKey,
    pub sources: &'a NumericalSources,
    pub candidate: &'a ModelVersionId,
    pub scope_key: &'a ScopeKey,
    pub report: &'a ModelReportId,
    pub stats: &'a QualifiedImageStats,
    pub lease: JobLease<'a>,
    pub snapshot: &'a [DependencyGeneration],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QualifiedImageRejection {
    LeaseLost,
    SupersededSources,
    UnknownReport(ModelReportId),
    ReportNotPass(AssessmentOutcome),
    SubjectMismatch,
    CandidateMismatch,
    ScopeMismatch,
    ReportInapplicable(ModelReportId),
    Invalidated,
    NotCurrent,
    DependencyAdvanced(DependencyRef),
    DependencyUnregistered(DependencyRef),
    RevokedDependency(DependencyRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QualifiedImageOutcome {
    Written,
    Rejected(QualifiedImageRejection),
}

#[derive(Debug, Clone, Copy)]
pub struct JobLease<'a> {
    pub job: &'a JobId,
    pub attempts: i64,
}

#[derive(Debug, Clone, Copy)]
pub struct SelectionRef<'a> {
    pub revision: &'a RealizationRevisionId,
    pub report: Option<&'a ModelReportId>,
}

#[derive(Debug, Clone, Copy)]
pub enum ExpectedSelection<'a> {
    Absent,
    Selected(SelectionRef<'a>),
}

#[derive(Debug, Clone, Copy)]
pub struct SupersedeExpectation<'a> {
    pub scope_key: &'a ScopeKey,
    pub expected: ExpectedSelection<'a>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectionRefOwned {
    pub revision: RealizationRevisionId,
    pub report: Option<ModelReportId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionRejection {
    LeaseLost,
    UnknownRevision(RealizationRevisionId),
    SupersededSources,
    AnchorChanged,
    WrongSubject {
        expected: SubjectKey,
        actual: SubjectKey,
    },
    Invalidated(RealizationRevisionId),
    TargetMismatch {
        pinned: FamilyTargetId,
        requested: FamilyTargetId,
    },
    FamilyTargetMismatch {
        expected: LookId,
        target: FamilyTargetId,
    },
    UnknownFamilyTarget(FamilyTargetId),
    TargetUnpublished(FamilyTargetId),
    TargetIneligible(FamilyTargetId),
    TargetInvalidated(FamilyTargetId),
    FamilyHeadInapplicable(LookId),
    FamilyHeadMismatch {
        expected: FamilyTargetId,
        actual: Option<FamilyTargetId>,
    },
    EnginePrerequisiteFailed(ModelReportId),
    PendingRegressed {
        selected: PendingGeneration,
        observed: PendingGeneration,
    },
    NotAccepted(RealizationStatus),
    SafetyFailed(CandidateSafety),
    SupersededEstimator,
    MissingReport,
    UnknownReport(ModelReportId),
    ReportSubjectMismatch(ModelReportId),
    ReportCandidateMismatch(ModelReportId),
    ReportTargetMismatch(ModelReportId),
    ReportScopeMismatch(ModelReportId),
    ReportInapplicable(ModelReportId),
    CalibrationHoldoutNotIndependent(ModelReportId),
    SupersessionStale(ScopeKey),
    DisjointSupersession(ScopeKey),
    SupersessionRequiresReport,
    OutcomeNotPass(AssessmentOutcome),
    CapabilityMismatch {
        required: QualificationCapability,
        actual: QualificationCapability,
    },
    DependencyAdvanced(DependencyRef),
    DependencyUnregistered(DependencyRef),
    RevokedDependency(DependencyRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionOutcome {
    Selected,
    Stale { actual: Option<SelectionRefOwned> },
    Rejected(SelectionRejection),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FamilySelectionOutcome {
    Selected,
    Stale { actual: Option<TargetVersion> },
    Rejected(SelectionRejection),
}

#[derive(Debug, Clone, Copy)]
pub struct FamilySelectionRef<'a> {
    pub target: &'a FamilyTargetId,
    pub report: Option<&'a ModelReportId>,
}

#[derive(Debug, Clone, Copy)]
pub enum ExpectedFamilySelection<'a> {
    Absent,
    Selected(FamilySelectionRef<'a>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilySelectionRefOwned {
    pub target: FamilyTargetId,
    pub report: Option<ModelReportId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FamilyProjectionOutcome {
    Selected,
    Stale {
        actual: Option<FamilySelectionRefOwned>,
    },
    Rejected(SelectionRejection),
}

pub struct FamilySelection<'a> {
    pub family: &'a LookId,
    pub sources: &'a NumericalSources,
    pub expected_anchor: Option<u32>,
    pub target: &'a FamilyTargetId,
    pub report: &'a ModelReportId,
    pub scope_key: &'a ScopeKey,
    pub expected: ExpectedFamilySelection<'a>,
    pub lease: JobLease<'a>,
    pub snapshot: &'a [DependencyGeneration],
    pub observed_pending: PendingGeneration,
}

pub struct RealizationSelection<'a> {
    pub subject: &'a SubjectKey,
    pub sources: &'a NumericalSources,
    pub expected_anchor: Option<u32>,
    pub use_: ProjectionUse,
    pub capability: QualificationCapability,
    pub scope_key: &'a ScopeKey,
    pub revision: &'a RealizationRevisionId,
    pub target: &'a FamilyTargetId,
    pub report: Option<&'a ModelReportId>,
    pub supersedes: &'a [SupersedeExpectation<'a>],
    pub expected: ExpectedSelection<'a>,
    pub lease: JobLease<'a>,
    pub snapshot: &'a [DependencyGeneration],
    pub observed_pending: PendingGeneration,
}

pub struct FamilySeed<'a> {
    pub family: &'a LookId,
    pub sources: &'a NumericalSources,
    pub expected_anchor: Option<u32>,
    pub target: &'a FamilyTargetId,
    pub safety: CandidateSafety,
    pub source_limited: bool,
    pub seed_bodies: &'a [BodyId],
    pub dependencies: &'a [DependencyRef],
    pub lease: JobLease<'a>,
    pub snapshot: &'a [DependencyGeneration],
    pub observed_pending: PendingGeneration,
}

pub struct FamilyAdvance<'a> {
    pub family: &'a LookId,
    pub sources: &'a NumericalSources,
    pub expected_anchor: Option<u32>,
    pub expected: TargetVersion,
    pub target: &'a FamilyTargetId,
    pub safety: CandidateSafety,
    pub source_limited: bool,
    pub report: Option<&'a ModelReportId>,
    pub dependencies: &'a [DependencyRef],
    pub lease: JobLease<'a>,
    pub snapshot: &'a [DependencyGeneration],
    pub observed_pending: PendingGeneration,
}

/// Head metadata a moderator restore records for its target.
pub struct RestoredHeadMetadata {
    pub source_limited: bool,
    pub safety: CandidateSafety,
    pub assessed_generation: PendingGeneration,
}

impl RestoredHeadMetadata {
    /// Metadata for a restored target accepted by a seed or advance: a qualified target carries a required report dependency, and acceptance records only passed safety checks.
    pub fn for_restored_target(
        eligibility: &TargetEligibility,
        assessed_generation: PendingGeneration,
    ) -> Self {
        Self {
            source_limited: !eligibility
                .dependencies
                .iter()
                .any(|dependency| dependency.required && dependency.kind == DependencyKind::Report),
            safety: CandidateSafety {
                numerical: SafetyCheck::Passed,
                release_gates: SafetyCheck::Passed,
            },
            assessed_generation,
        }
    }
}

pub struct BundleSelection<'a> {
    pub body: &'a BodyId,
    pub epoch: u32,
    pub use_: ProjectionUse,
    pub id: &'a MatchBundleRevisionId,
    pub expected: Option<&'a MatchBundleRevisionId>,
    pub lease: JobLease<'a>,
    pub sources: &'a NumericalSources,
    pub snapshot: &'a [DependencyGeneration],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidationSummary {
    pub projections: u64,
    pub family_heads: u64,
    pub target_eligibilities: u64,
    pub bundles: u64,
    pub reports: u64,
}

impl InvalidationSummary {
    fn merge(&mut self, other: Self) {
        self.projections += other.projections;
        self.family_heads += other.family_heads;
        self.target_eligibilities += other.target_eligibilities;
        self.bundles += other.bundles;
        self.reports += other.reports;
    }

    fn any(&self) -> bool {
        self.projections > 0
            || self.family_heads > 0
            || self.target_eligibilities > 0
            || self.bundles > 0
            || self.reports > 0
    }
}

pub struct NewBundleRevision<'a> {
    pub body: &'a BodyId,
    pub epoch: u32,
    pub manifest: &'a str,
    pub artifacts: &'a [ArtifactBinding],
    pub dependencies: &'a [DependencyRef],
}

pub struct StoredBundleRevision {
    pub id: MatchBundleRevisionId,
    pub revision: MatchBundleRevision,
    pub manifest: String,
    pub artifacts: Vec<ArtifactBinding>,
    pub dependencies: Vec<DependencyRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentBundle {
    pub body: BodyId,
    pub epoch: u32,
    pub use_: ProjectionUse,
    pub bundle: MatchBundleRevisionId,
    pub applicability: Applicability,
}

pub struct CurrentBundleSim {
    pub subject: SubjectKey,
    pub selection: CurrentBundle,
    pub report: Option<ModelReportId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleSelectionRejection {
    LeaseLost,
    SupersededSources,
    UnknownBundle(MatchBundleRevisionId),
    Invalidated(MatchBundleRevisionId),
    SupersededEstimator,
    MissingQualification(RealizationRevisionId),
    BodyMismatch { expected: BodyId, actual: BodyId },
    EpochMismatch { expected: u32, actual: u32 },
    UseNotSelectable(ProjectionUse),
    DependencyAdvanced(DependencyRef),
    DependencyUnregistered(DependencyRef),
    RevokedDependency(DependencyRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BundleSelectionOutcome {
    Selected,
    Stale {
        actual: Option<MatchBundleRevisionId>,
    },
    Rejected(BundleSelectionRejection),
}

/// Whether a family cohort's latest revision may still be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FamilyCohortState {
    /// No cohort revision exists for the family and role.
    Empty,
    /// The latest revision is usable; `members` is its membership.
    Current,
    /// The latest admitted cohort's admission no longer applies; `members` is empty.
    Inapplicable {
        report: Option<ModelReportId>,
        reason: FamilyCohortInapplicable,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FamilyCohortInapplicable {
    /// The cohort revision has no admission row.
    MissingAdmission,
    /// The admission report row is absent.
    UnknownReport,
    /// The admission report does not bind this family, target and capability with a pass.
    WrongBinding,
    /// The admission report's dependencies changed or were revoked.
    NotApplicable,
    /// The admission report's engine prerequisite no longer passes.
    EnginePrerequisiteFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyCohort {
    pub state: FamilyCohortState,
    pub report: Option<ModelReportId>,
    pub members: Vec<CohortMember>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvidenceRequestOrigin {
    Report(ModelReportId),
    PreCandidate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvidenceRequest {
    pub origin: EvidenceRequestOrigin,
    pub subject: ModelSubject,
    pub subject_key: SubjectKey,
    pub capability: QualificationCapability,
    pub request: EvidenceRequest,
    pub observed_groups: Option<u32>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservedVersionKind {
    Family,
    Realization,
}

impl ReservedVersionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Family => "family",
            Self::Realization => "realization",
        }
    }

    /// # Errors
    /// A value outside the closed set.
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "family" => Ok(Self::Family),
            "realization" => Ok(Self::Realization),
            other => Err(StoreError::InvalidInput(format!(
                "unknown reserved version kind `{other}`"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservedVersion {
    pub kind: ReservedVersionKind,
    pub version: u32,
    pub target: Option<FamilyTargetId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealizationStage {
    Native,
    Recipe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealizationEstimator {
    ComponentJoint,
    FamilyUpdate,
    Conditional,
    Diagnostic,
}

impl RealizationEstimator {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ComponentJoint => "component_joint",
            Self::FamilyUpdate => "family_update",
            Self::Conditional => "conditional",
            Self::Diagnostic => "diagnostic",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "component_joint" => Ok(Self::ComponentJoint),
            "family_update" => Ok(Self::FamilyUpdate),
            "conditional" => Ok(Self::Conditional),
            "diagnostic" => Ok(Self::Diagnostic),
            _ => Err(StoreError::InvalidInput(format!(
                "unknown realization estimator `{value}`"
            ))),
        }
    }
}

pub struct NewRealizationRevision<'a> {
    pub subject: &'a BodyRealizationId,
    pub version: RealizationVersion,
    pub stage: RealizationStage,
    pub estimator: RealizationEstimator,
    pub target: &'a FamilyTargetId,
    pub body_state_version: BodyStateVersion,
    pub input_transform_version: u32,
    pub realization_params_version: u32,
    pub control_response_version: u32,
    pub clip_k: f64,
    pub fit_sample_counts: Option<looklab_schema::FitSampleCounts>,
    pub status: RealizationStatus,
    pub status_reason: Option<&'a str>,
    pub safety: CandidateSafety,
    pub artifacts: &'a [ArtifactBinding],
    pub dependencies: &'a [DependencyRef],
}

pub struct StoredRealizationRevision {
    pub id: RealizationRevisionId,
    pub subject: BodyRealizationId,
    pub version: RealizationVersion,
    pub target: FamilyTargetId,
    pub estimator: RealizationEstimator,
    estimator_superseded: bool,
    invalidated: bool,
    pub body_state_version: BodyStateVersion,
    pub input_transform_version: u32,
    pub realization_params_version: u32,
    pub control_response_version: u32,
    pub clip_k: f64,
    pub fit_sample_counts: Option<looklab_schema::FitSampleCounts>,
    pub status: RealizationStatus,
    pub safety: CandidateSafety,
    pub artifacts: Vec<ArtifactBinding>,
    pub dependencies: Vec<DependencyRef>,
}

impl StoredRealizationRevision {
    #[must_use]
    pub fn selectable_candidate(&self) -> bool {
        self.status == RealizationStatus::Candidate
            && self.safety.accepted()
            && self.estimator != RealizationEstimator::Diagnostic
            && !self.estimator_superseded
            && !self.invalidated
    }
}

pub fn preferred_realization_revisions(
    revisions: &[StoredRealizationRevision],
) -> impl DoubleEndedIterator<Item = &StoredRealizationRevision> {
    revisions
        .iter()
        .filter(|revision| !revision.estimator_superseded)
}

pub struct StoredReport {
    pub id: ModelReportId,
    pub report: ModelReport,
    pub dependencies: Vec<DependencyRef>,
    pub artifacts: Vec<ArtifactBinding>,
}

pub struct QualifiedSelection {
    pub projection: looklab_schema::CurrentProjection,
    pub report: ModelReport,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SubjectState {
    pub anchor_revision: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubjectRevisionRole {
    Target,
    Native,
    Recipe,
    Diagnostic,
}

impl SubjectRevisionRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::Native => "native",
            Self::Recipe => "recipe",
            Self::Diagnostic => "diagnostic",
        }
    }
}

pub async fn register_subject(
    conn: &mut SqliteConnection,
    subject: &ModelSubject,
    now: i64,
) -> Result<SubjectKey> {
    let key = subject.key();
    let (kind, family, body, epoch, native_sim) = match subject {
        ModelSubject::SharedFamily { family } => {
            ("shared_family", Some(family.as_str()), None, None, None)
        }
        ModelSubject::BodyRealization { realization } => (
            "body_realization",
            None,
            Some(realization.body.as_str()),
            Some(i64::from(realization.epoch.get())),
            Some(realization.native_sim.as_str()),
        ),
    };
    sqlx::query(
        "INSERT INTO model_subjects (key, kind, family, body, epoch, native_sim, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (key) DO NOTHING",
    )
    .bind(key.as_str())
    .bind(kind)
    .bind(family)
    .bind(body)
    .bind(epoch)
    .bind(native_sim)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(key)
}

pub async fn register_body_realization(
    conn: &mut SqliteConnection,
    schema: &ControlSchema,
    body: &BodyId,
    epoch: u32,
    native_sim: &SimKey,
    now: i64,
) -> Result<BodyRealizationId> {
    if schema.body != *body {
        return Err(StoreError::SchemaBodyMismatch {
            schema: schema.body.clone(),
            body: body.clone(),
        });
    }
    let Some(epoch_entry) = schema.epochs.iter().find(|candidate| candidate.id == epoch) else {
        return Err(StoreError::UnknownEpoch {
            body: body.clone(),
            epoch,
        });
    };
    if epoch_entry.native_sim(native_sim).is_none() {
        return Err(StoreError::UnknownNativeSim {
            body: body.clone(),
            epoch,
            sim: native_sim.clone(),
        });
    }
    let realization = BodyRealizationId {
        body: body.clone(),
        epoch: ControlEpochId::new(epoch),
        native_sim: native_sim.clone(),
    };
    register_subject(
        conn,
        &ModelSubject::BodyRealization {
            realization: realization.clone(),
        },
        now,
    )
    .await?;
    Ok(realization)
}

pub async fn reserved_version(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<Option<ReservedVersion>> {
    let row = sqlx::query(
        "SELECT kind, version, target FROM model_reserved_versions WHERE subject_key = ?",
    )
    .bind(subject.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        let version: i64 = row.try_get("version")?;
        let target: Option<String> = row.try_get("target")?;
        Ok(ReservedVersion {
            kind: ReservedVersionKind::parse(row.try_get::<String, _>("kind")?.as_str())?,
            version: u32::try_from(version).unwrap_or(0),
            target: target
                .map(|value| FamilyTargetId::parse(&value))
                .transpose()?,
        })
    })
    .transpose()
}

pub async fn release_reserved_version(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<()> {
    sqlx::query("DELETE FROM model_reserved_versions WHERE subject_key = ?")
        .bind(subject.as_str())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Drops a provisional family version and its reservation after a candidate does not publish.
pub async fn discard_reserved_family_version(
    conn: &mut SqliteConnection,
    family: &LookId,
    version: TargetVersion,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM model_reserved_versions
         WHERE subject_key = ? AND kind = 'family' AND version = ?",
    )
    .bind(SubjectKey::for_family(family).as_str())
    .bind(i64::from(version.get()))
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "DELETE FROM look_versions
         WHERE look = ? AND version = ? AND status = 'provisional'
           AND NOT EXISTS (
               SELECT 1 FROM version_manifests m WHERE m.look_version_id = look_versions.id
           )",
    )
    .bind(family.as_str())
    .bind(i64::from(version.get()))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn reserve_family_version(
    conn: &mut SqliteConnection,
    family: &LookId,
    now: i64,
) -> Result<FamilyTargetId> {
    let key = register_subject(
        conn,
        &ModelSubject::SharedFamily {
            family: family.clone(),
        },
        now,
    )
    .await?;
    if let Some(reserved) = reserved_version(conn, &key).await?
        && reserved.kind == ReservedVersionKind::Family
        && let Some(version) = TargetVersion::new(reserved.version)
    {
        return Ok(FamilyTargetId {
            family: family.clone(),
            version,
        });
    }
    let next: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) + 1 FROM look_versions WHERE look = ?",
    )
    .bind(family.as_str())
    .fetch_one(&mut *conn)
    .await?;
    let version = TargetVersion::new(u32::try_from(next).unwrap_or(0))
        .ok_or_else(|| StoreError::InvalidInput("family version overflow".to_owned()))?;
    let target = FamilyTargetId {
        family: family.clone(),
        version,
    };
    sqlx::query(
        "INSERT INTO look_versions (id, look, version, status, created_at)
         VALUES (?, ?, ?, 'provisional', ?)",
    )
    .bind(LookVersionId::new().as_str())
    .bind(family.as_str())
    .bind(i64::from(version.get()))
    .bind(now)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO model_reserved_versions (subject_key, kind, version, target, reserved_at)
         VALUES (?, 'family', ?, ?, ?)
         ON CONFLICT (subject_key) DO UPDATE
         SET kind = excluded.kind, version = excluded.version,
             target = excluded.target, reserved_at = excluded.reserved_at",
    )
    .bind(key.as_str())
    .bind(i64::from(version.get()))
    .bind(target.to_key())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(target)
}

pub async fn reserve_realization_version(
    conn: &mut SqliteConnection,
    subject: &BodyRealizationId,
    target: &FamilyTargetId,
    now: i64,
) -> Result<(RealizationRevisionId, RealizationVersion)> {
    let key = register_subject(
        conn,
        &ModelSubject::BodyRealization {
            realization: subject.clone(),
        },
        now,
    )
    .await?;
    let existing: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) FROM model_realization_revisions
         WHERE subject_key = ?",
    )
    .bind(key.as_str())
    .fetch_one(&mut *conn)
    .await?;
    let reserved = reserved_version(conn, &key).await?;
    let version = match reserved {
        Some(reserved)
            if reserved.kind == ReservedVersionKind::Realization
                && i64::from(reserved.version) > existing =>
        {
            RealizationVersion::new(reserved.version)
        }
        _ => u32::try_from(existing)
            .ok()
            .and_then(|existing| existing.checked_add(1))
            .and_then(RealizationVersion::new),
    }
    .ok_or_else(|| StoreError::InvalidInput("realization version overflow".to_owned()))?;
    sqlx::query(
        "INSERT INTO model_reserved_versions (subject_key, kind, version, target, reserved_at)
         VALUES (?, 'realization', ?, ?, ?)
         ON CONFLICT (subject_key) DO UPDATE
         SET kind = excluded.kind, version = excluded.version,
             target = excluded.target, reserved_at = excluded.reserved_at",
    )
    .bind(key.as_str())
    .bind(i64::from(version.get()))
    .bind(target.to_key())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let id = RealizationRevisionId::for_version(&looklab_schema::BodyRealizationVersionId {
        realization: subject.clone(),
        version,
        target: target.clone(),
    });
    Ok((id, version))
}

pub async fn reserve_body_state(
    conn: &mut SqliteConnection,
    body: &BodyId,
    stage: BodyStateStage,
    now: i64,
) -> Result<BodyStateVersion> {
    let reserved: Option<(i64, String)> =
        sqlx::query_as("SELECT version, stage FROM model_body_state_reservations WHERE body = ?")
            .bind(body.as_str())
            .fetch_optional(&mut *conn)
            .await?;
    if let Some((version, reserved_stage)) = reserved
        && reserved_stage == stage.as_str()
        && let Some(version) = BodyStateVersion::new(u32::try_from(version).unwrap_or(0))
    {
        return Ok(version);
    }
    let states: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) FROM model_body_states WHERE body = ?",
    )
    .bind(body.as_str())
    .fetch_one(&mut *conn)
    .await?;
    let reservations: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) FROM model_body_state_reservations WHERE body = ?",
    )
    .bind(body.as_str())
    .fetch_one(&mut *conn)
    .await?;
    let next = states.max(reservations) + 1;
    let version = BodyStateVersion::new(u32::try_from(next).unwrap_or(0))
        .ok_or_else(|| StoreError::InvalidInput("body state version overflow".to_owned()))?;
    sqlx::query(
        "INSERT INTO model_body_state_reservations (body, version, stage, reserved_at)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (body) DO UPDATE
         SET version = excluded.version, stage = excluded.stage, reserved_at = excluded.reserved_at",
    )
    .bind(body.as_str())
    .bind(i64::from(version.get()))
    .bind(stage.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(version)
}

pub async fn insert_body_state(
    conn: &mut SqliteConnection,
    record: &BodyStateRecord,
    snapshot: &[DependencyGeneration],
    now: i64,
) -> Result<BodyStateVersion> {
    if record.pins.input_transform.role != ArtifactRole::InputTransform
        || record.pins.body_params.role != ArtifactRole::BodyRealizationParams
        || record.pins.gauge.role != ArtifactRole::Gauge
        || record
            .pins
            .profile
            .as_ref()
            .is_some_and(|profile| profile.role != ArtifactRole::CalibrationProfile)
    {
        return Err(StoreError::InvalidInput(
            "body state pins must use transform, body-params, gauge and calibration-profile roles"
                .to_owned(),
        ));
    }
    let expected = snapshot_map(snapshot);
    for dependency in record
        .dependencies
        .iter()
        .filter(|dependency| dependency.required)
    {
        if revoked_dependency(conn, dependency).await? {
            return Err(StoreError::RevokedDependency {
                dependency: dependency.clone(),
            });
        }
        let Some(observed) = expected.get(&(dependency.kind, dependency.target.clone())) else {
            return Err(StoreError::UnregisteredDependency {
                dependency: dependency.clone(),
            });
        };
        let Some(current) = dependency_generation(conn, dependency).await? else {
            return Err(StoreError::UnregisteredDependency {
                dependency: dependency.clone(),
            });
        };
        if current != *observed {
            return Err(StoreError::StaleDependency {
                dependency: dependency.clone(),
            });
        }
    }
    let reserved: Option<(i64, String)> =
        sqlx::query_as("SELECT version, stage FROM model_body_state_reservations WHERE body = ?")
            .bind(record.body.as_str())
            .fetch_optional(&mut *conn)
            .await?;
    match reserved {
        Some((version, stage))
            if i64::from(record.version.get()) == version && stage == record.stage.as_str() => {}
        Some(_) => {
            return Err(StoreError::InvalidInput(
                "body state version does not match its reservation".to_owned(),
            ));
        }
        None => {
            let existing: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(version), 0) FROM model_body_states WHERE body = ?",
            )
            .bind(record.body.as_str())
            .fetch_one(&mut *conn)
            .await?;
            if i64::from(record.version.get()) <= existing {
                return Err(StoreError::InvalidInput(
                    "body state version was already used".to_owned(),
                ));
            }
        }
    }
    let inserted = sqlx::query(
        "INSERT INTO model_body_states
         (body, version, stage, profile_sha256, input_transform_sha256, body_params_sha256,
          gauge_sha256, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (body, version) DO NOTHING",
    )
    .bind(record.body.as_str())
    .bind(i64::from(record.version.get()))
    .bind(record.stage.as_str())
    .bind(
        record
            .pins
            .profile
            .as_ref()
            .map(|profile| profile.sha256.to_hex()),
    )
    .bind(record.pins.input_transform.sha256.to_hex())
    .bind(record.pins.body_params.sha256.to_hex())
    .bind(record.pins.gauge.sha256.to_hex())
    .bind(now)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 0
        && body_state(conn, &record.body, record.version)
            .await?
            .as_ref()
            != Some(record)
    {
        return Err(StoreError::InvalidInput(
            "body state version already holds different pins".to_owned(),
        ));
    }
    insert_dependency_edges(
        conn,
        "body_state",
        &DependencyTarget::body_state(&record.body, record.version).to_string(),
        &record.dependencies,
        now,
    )
    .await?;
    sqlx::query("DELETE FROM model_body_state_reservations WHERE body = ?")
        .bind(record.body.as_str())
        .execute(&mut *conn)
        .await?;
    Ok(record.version)
}

pub async fn body_state(
    conn: &mut SqliteConnection,
    body: &BodyId,
    version: BodyStateVersion,
) -> Result<Option<BodyStateRecord>> {
    let row = sqlx::query(
        "SELECT stage, profile_sha256, input_transform_sha256, body_params_sha256,
                gauge_sha256
         FROM model_body_states WHERE body = ? AND version = ?",
    )
    .bind(body.as_str())
    .bind(i64::from(version.get()))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let owner = DependencyTarget::body_state(body, version).to_string();
    Ok(Some(BodyStateRecord {
        body: body.clone(),
        version,
        stage: BodyStateStage::parse(row.try_get::<String, _>("stage")?.as_str())?,
        pins: BodyStatePins {
            profile: row
                .try_get::<Option<String>, _>("profile_sha256")?
                .map(|sha256| {
                    Ok::<ArtifactBinding, StoreError>(ArtifactBinding {
                        sha256: Sha256Hex::parse(&sha256)
                            .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                        role: ArtifactRole::CalibrationProfile,
                    })
                })
                .transpose()?,
            input_transform: ArtifactBinding {
                sha256: Sha256Hex::parse(&row.try_get::<String, _>("input_transform_sha256")?)
                    .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                role: ArtifactRole::InputTransform,
            },
            body_params: ArtifactBinding {
                sha256: Sha256Hex::parse(&row.try_get::<String, _>("body_params_sha256")?)
                    .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                role: ArtifactRole::BodyRealizationParams,
            },
            gauge: ArtifactBinding {
                sha256: Sha256Hex::parse(&row.try_get::<String, _>("gauge_sha256")?)
                    .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                role: ArtifactRole::Gauge,
            },
        },
        dependencies: dependencies(conn, "body_state", &owner).await?,
    }))
}

pub async fn component_published_body_state(
    conn: &mut SqliteConnection,
    body: &BodyId,
    transform_version: u32,
) -> Result<Option<BodyStateRecord>> {
    let version: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(revision.body_state_version)
         FROM model_realization_revisions revision
         JOIN model_body_states state ON state.body = revision.body AND state.version = revision.body_state_version
         WHERE revision.body = ? AND revision.input_transform_version = ?
           AND revision.estimator = 'component_joint' AND revision.status = 'candidate'
           AND state.stage = 'published'",
    )
    .bind(body.as_str())
    .bind(i64::from(transform_version))
    .fetch_one(&mut *conn)
    .await?;
    match version.and_then(|version| BodyStateVersion::new(u32::try_from(version).ok()?)) {
        Some(version) => body_state(conn, body, version).await,
        None => Ok(None),
    }
}

pub async fn component_fitted_realization(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    target: &FamilyTargetId,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM model_realization_revisions
         WHERE subject_key = ? AND family = ? AND target_version = ?
           AND estimator = 'component_joint')",
    )
    .bind(subject.as_str())
    .bind(target.family.as_str())
    .bind(i64::from(target.version.get()))
    .fetch_one(&mut *conn)
    .await?)
}

pub async fn realization_estimator_superseded(
    conn: &mut SqliteConnection,
    revision: &RealizationRevisionId,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM model_superseded_realization_estimators WHERE id = ?)",
    )
    .bind(revision.as_str())
    .fetch_one(&mut *conn)
    .await?)
}

pub async fn latest_body_state(
    conn: &mut SqliteConnection,
    body: &BodyId,
    stage: BodyStateStage,
) -> Result<Option<BodyStateRecord>> {
    let version: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(version) FROM model_body_states WHERE body = ? AND stage = ?",
    )
    .bind(body.as_str())
    .bind(stage.as_str())
    .fetch_one(&mut *conn)
    .await?;
    let Some(version) =
        version.and_then(|version| BodyStateVersion::new(u32::try_from(version).unwrap_or(0)))
    else {
        return Ok(None);
    };
    body_state(conn, body, version).await
}

pub async fn body_states(
    conn: &mut SqliteConnection,
    body: Option<&BodyId>,
) -> Result<Vec<BodyStateRecord>> {
    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT body, version FROM model_body_states
         WHERE (? IS NULL OR body = ?)
         ORDER BY body, version",
    )
    .bind(body.map(BodyId::as_str))
    .bind(body.map(BodyId::as_str))
    .fetch_all(&mut *conn)
    .await?;
    let mut states = Vec::new();
    for (body, version) in rows {
        let version = BodyStateVersion::new(u32::try_from(version).unwrap_or(0))
            .ok_or_else(|| StoreError::InvalidInput("invalid body state version".to_owned()))?;
        if let Some(state) = body_state(conn, &body_id(&body)?, version).await? {
            states.push(state);
        }
    }
    Ok(states)
}

pub async fn insert_realization_revision(
    conn: &mut SqliteConnection,
    revision: &NewRealizationRevision<'_>,
    now: i64,
) -> Result<RealizationVersion> {
    if revision.estimator == RealizationEstimator::ComponentJoint {
        return Err(StoreError::InvalidInput(
            "component_joint is a historical estimator".to_owned(),
        ));
    }
    if !(revision.clip_k.is_finite() && revision.clip_k > 0.0) {
        return Err(StoreError::InvalidInput(
            "clip_k must be finite and positive".to_owned(),
        ));
    }
    let subject_key = register_subject(
        conn,
        &ModelSubject::BodyRealization {
            realization: revision.subject.clone(),
        },
        now,
    )
    .await?;
    let target_exists: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM look_versions WHERE look = ? AND version = ?")
            .bind(revision.target.family.as_str())
            .bind(i64::from(revision.target.version.get()))
            .fetch_one(&mut *conn)
            .await?;
    if target_exists == 0 {
        return Err(StoreError::UnknownFamilyTarget(revision.target.clone()));
    }
    if body_state(conn, &revision.subject.body, revision.body_state_version)
        .await?
        .is_none()
    {
        return Err(StoreError::UnknownBodyState {
            body: revision.subject.body.clone(),
            version: revision.body_state_version,
        });
    }
    let version = revision.version;
    let existing: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(version), 0) FROM model_realization_revisions
         WHERE subject_key = ?",
    )
    .bind(subject_key.as_str())
    .fetch_one(&mut *conn)
    .await?;
    if i64::from(version.get()) <= existing {
        return Err(StoreError::InvalidInput(
            "realization version was already used".to_owned(),
        ));
    }
    if let Some(reserved) = reserved_version(conn, &subject_key).await?
        && reserved.kind == ReservedVersionKind::Realization
        && reserved.version != version.get()
    {
        return Err(StoreError::InvalidInput(
            "realization version does not match its reservation".to_owned(),
        ));
    }
    let id = RealizationRevisionId::for_version(&looklab_schema::BodyRealizationVersionId {
        realization: revision.subject.clone(),
        version,
        target: revision.target.clone(),
    });
    sqlx::query(
        "INSERT INTO model_realization_revisions
         (id, subject_key, body, version, family, target_version, body_state_version,
          input_transform_version, realization_params_version, control_response_version, clip_k,
          status, status_reason, numerical, release_gates, created_at, estimator, fit_sample_counts)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.as_str())
    .bind(subject_key.as_str())
    .bind(revision.subject.body.as_str())
    .bind(i64::from(version.get()))
    .bind(revision.target.family.as_str())
    .bind(i64::from(revision.target.version.get()))
    .bind(i64::from(revision.body_state_version.get()))
    .bind(i64::from(revision.input_transform_version))
    .bind(i64::from(revision.realization_params_version))
    .bind(i64::from(revision.control_response_version))
    .bind(revision.clip_k)
    .bind(revision.status.as_str())
    .bind(revision.status_reason)
    .bind(revision.safety.numerical.as_str())
    .bind(revision.safety.release_gates.as_str())
    .bind(now)
    .bind(revision.estimator.as_str())
    .bind(
        revision
            .fit_sample_counts
            .map(|counts| serde_json::to_string(&counts))
            .transpose()?,
    )
    .execute(&mut *conn)
    .await?;
    for artifact in revision.artifacts {
        insert_artifact(conn, "realization_revision", id.as_str(), *artifact, now).await?;
    }
    let mut edges = revision.dependencies.to_vec();
    let family_dependency = DependencyRef::required(
        DependencyKind::FamilyVersion,
        DependencyTarget::family_version(revision.target),
    );
    if !edges.contains(&family_dependency) {
        edges.push(family_dependency);
    }
    let body_dependency = DependencyRef::required(
        DependencyKind::BodyState,
        DependencyTarget::body_state(&revision.subject.body, revision.body_state_version),
    );
    if !edges.contains(&body_dependency) {
        edges.push(body_dependency);
    }
    insert_dependency_edges(conn, "realization_revision", id.as_str(), &edges, now).await?;
    let role = match (revision.status, revision.stage) {
        (RealizationStatus::Diagnostic, _) => SubjectRevisionRole::Diagnostic,
        (RealizationStatus::Candidate, RealizationStage::Native) => SubjectRevisionRole::Native,
        (RealizationStatus::Candidate, RealizationStage::Recipe) => SubjectRevisionRole::Recipe,
    };
    record_subject_revision(conn, &subject_key, version.get(), role, None, None, now).await?;
    release_reserved_version(conn, &subject_key).await?;
    Ok(version)
}

pub async fn record_realization_fit_contributions(
    conn: &mut SqliteConnection,
    id: &RealizationRevisionId,
    stage: RealizationStage,
    membership: &EvidenceMembership,
) -> Result<()> {
    for role in &membership.roles {
        if role.role != EvidenceRole::Training {
            continue;
        }
        sqlx::query(
            "INSERT INTO model_realization_fit_contributions (revision_id, contribution_id)
             SELECT ?, id FROM contributions WHERE id = ? AND (? OR intent = 'native')",
        )
        .bind(id.as_str())
        .bind(role.contribution.as_str())
        .bind(stage == RealizationStage::Recipe)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub struct PinnedFitOutcome<'a> {
    pub subject: &'a BodyRealizationId,
    pub target: &'a FamilyTargetId,
    pub scope: looklab_schema::PinnedFitScope,
    pub fit_digest: Sha256Hex,
    pub waiting: Option<looklab_schema::NotFittedReason>,
    pub completed: bool,
    pub created_at: i64,
}

pub async fn record_pinned_fit_outcome<'a>(
    conn: &mut SqliteConnection,
    outcome: PinnedFitOutcome<'_>,
    captures: impl IntoIterator<Item = (ImageRef, &'a looklab_schema::CaptureEligibility)>,
) -> Result<()> {
    let key = ModelSubject::BodyRealization {
        realization: outcome.subject.clone(),
    }
    .key();
    let digest = outcome.fit_digest.to_hex();
    sqlx::query(
        "INSERT OR REPLACE INTO model_pinned_fit_outcomes
          (subject_key, target, scope, fit_digest, waiting_reason, completed, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(key.as_str())
    .bind(serde_json::to_string(outcome.target)?)
    .bind(outcome.scope.as_str())
    .bind(&digest)
    .bind(
        outcome
            .waiting
            .map(|reason| serde_json::to_string(&reason))
            .transpose()?,
    )
    .bind(outcome.completed)
    .bind(outcome.created_at)
    .execute(&mut *conn)
    .await?;
    for (image, eligibility) in captures {
        sqlx::query(
            "INSERT INTO model_pinned_fit_captures
                (subject_key, scope, fit_digest, contribution_id, image_id, eligibility)
             SELECT ?, ?, ?, contribution_id, id, ? FROM contribution_images WHERE id = ?",
        )
        .bind(key.as_str())
        .bind(outcome.scope.as_str())
        .bind(&digest)
        .bind(serde_json::to_string(eligibility)?)
        .bind(image.as_str())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub async fn pinned_native_waiting(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    target: &FamilyTargetId,
) -> Result<bool> {
    let waiting: Option<Option<String>> = sqlx::query_scalar(
        "SELECT CASE WHEN completed THEN waiting_reason END FROM model_pinned_fit_outcomes
         WHERE subject_key = ? AND target = ? AND scope = 'realization'
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(subject.as_str())
    .bind(serde_json::to_string(target)?)
    .fetch_optional(conn)
    .await?;
    Ok(waiting.flatten().is_some())
}

pub async fn record_pinned_fit_publication(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    scope: looklab_schema::PinnedFitScope,
    digest: Sha256Hex,
    revision: &RealizationRevisionId,
) -> Result<()> {
    sqlx::query(
        "UPDATE model_pinned_fit_outcomes SET published_revision = ?
         WHERE subject_key = ? AND scope = ? AND fit_digest = ? AND waiting_reason IS NULL",
    )
    .bind(revision.as_str())
    .bind(subject.as_str())
    .bind(scope.as_str())
    .bind(digest.to_hex())
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn pinned_capture_notices(
    db: &SqlitePool,
    contribution: Option<&ContributionRef>,
) -> Result<Vec<looklab_schema::PinnedCaptureNotice>> {
    let rows = sqlx::query(
        "SELECT o.subject_key, o.target, o.scope, o.fit_digest, o.waiting_reason, o.completed, o.published_revision,
                sibling.waiting_reason AS complementary_waiting,
                sibling.published_revision AS complementary_published_revision,
                c.contribution_id, c.image_id, c.eligibility
         FROM model_pinned_fit_captures c
         JOIN model_pinned_fit_outcomes o USING (subject_key, scope, fit_digest)
         LEFT JOIN model_pinned_fit_outcomes sibling
           ON sibling.subject_key = o.subject_key AND sibling.fit_digest = o.fit_digest
           AND ((o.scope = 'realization' AND sibling.scope = 'recipe')
             OR (o.scope = 'recipe' AND sibling.scope = 'realization'))
         WHERE (? IS NULL OR c.contribution_id = ?)
           AND NOT EXISTS (
             SELECT 1 FROM model_pinned_fit_outcomes newer
             WHERE newer.subject_key = o.subject_key AND newer.scope = o.scope
               AND (newer.created_at, newer.rowid) > (o.created_at, o.rowid)
           )
         ORDER BY o.subject_key, o.scope, c.image_id",
    )
    .bind(contribution.map(ContributionRef::as_str))
    .bind(contribution.map(ContributionRef::as_str))
    .fetch_all(db)
    .await?;
    rows.iter()
        .map(|row| {
            let ModelSubject::BodyRealization { realization } =
                parse_subject(row.try_get("subject_key")?)?
            else {
                return Err(StoreError::InvalidInput(
                    "pinned fit subject is not a body realization".to_owned(),
                ));
            };
            let scope = match row.try_get::<&str, _>("scope")? {
                "realization" => looklab_schema::PinnedFitScope::Realization,
                "recipe" => looklab_schema::PinnedFitScope::Recipe,
                "experimental_calibration" => {
                    looklab_schema::PinnedFitScope::ExperimentalCalibration
                }
                _ => {
                    return Err(StoreError::InvalidInput(
                        "invalid pinned fit scope".to_owned(),
                    ));
                }
            };
            Ok(looklab_schema::PinnedCaptureNotice {
                subject: realization,
                target: serde_json::from_str(row.try_get("target")?)?,
                scope,
                fit_digest: Sha256Hex::parse(row.try_get("fit_digest")?)
                    .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                waiting: row
                    .try_get::<Option<&str>, _>("waiting_reason")?
                    .map(serde_json::from_str)
                    .transpose()?,
                completed: row.try_get("completed")?,
                published_revision: row
                    .try_get::<Option<String>, _>("published_revision")?
                    .map(RealizationRevisionId::new)
                    .transpose()?,
                complementary_waiting: row
                    .try_get::<Option<&str>, _>("complementary_waiting")?
                    .map(serde_json::from_str)
                    .transpose()?,
                complementary_published_revision: row
                    .try_get::<Option<String>, _>("complementary_published_revision")?
                    .map(RealizationRevisionId::new)
                    .transpose()?,
                contribution: ContributionRef::new(row.try_get::<String, _>("contribution_id")?)?,
                image: ImageRef::new(row.try_get::<String, _>("image_id")?)?,
                eligibility: serde_json::from_str(row.try_get("eligibility")?)?,
            })
        })
        .collect()
}

pub async fn realization_fit_notices(
    db: &SqlitePool,
    contribution: Option<&ContributionRef>,
) -> Result<Vec<looklab_schema::FitSampleNotice>> {
    let query = if let Some(contribution) = contribution {
        sqlx::query(
            "SELECT r.subject_key, r.family, r.target_version, r.version, r.fit_sample_counts
             FROM model_realization_fit_contributions c
             JOIN model_realization_revisions r ON r.id = c.revision_id
             WHERE c.contribution_id = ? AND r.status = 'candidate'
               AND json_extract(r.fit_sample_counts, '$.excluded.samples') > 0
             ORDER BY r.subject_key, r.version",
        )
        .bind(contribution.as_str())
    } else {
        sqlx::query(
            "SELECT r.subject_key, r.family, r.target_version, r.version, r.fit_sample_counts
             FROM model_realization_revisions r
             WHERE r.status = 'candidate'
               AND json_extract(r.fit_sample_counts, '$.excluded.samples') > 0
             ORDER BY r.subject_key, r.version",
        )
    };
    let rows = query.fetch_all(db).await?;
    rows.iter()
        .map(|row| {
            let ModelSubject::BodyRealization { realization } =
                parse_subject(row.try_get("subject_key")?)?
            else {
                return Err(StoreError::InvalidInput(
                    "fit notice subject is not a body realization".to_owned(),
                ));
            };
            let version = RealizationVersion::new(
                u32::try_from(row.try_get::<i64, _>("version")?).unwrap_or(0),
            )
            .ok_or_else(|| StoreError::InvalidInput("invalid realization version".to_owned()))?;
            let target = FamilyTargetId {
                family: look_id(row.try_get("family")?)?,
                version: TargetVersion::new(
                    u32::try_from(row.try_get::<i64, _>("target_version")?).unwrap_or(0),
                )
                .ok_or_else(|| StoreError::InvalidInput("invalid target version".to_owned()))?,
            };
            Ok(looklab_schema::FitSampleNotice {
                fit: looklab_schema::BodyRealizationVersionId {
                    realization,
                    version,
                    target,
                },
                counts: serde_json::from_str(row.try_get("fit_sample_counts")?)?,
            })
        })
        .collect()
}

pub async fn realization_revision(
    conn: &mut SqliteConnection,
    id: &RealizationRevisionId,
) -> Result<Option<StoredRealizationRevision>> {
    let row = sqlx::query(
        "SELECT subject_key, version, family, target_version, body_state_version,
                input_transform_version, realization_params_version, control_response_version,
                clip_k, status, numerical, release_gates, estimator,
                fit_sample_counts,
                EXISTS (SELECT 1 FROM model_superseded_realization_estimators s
                        WHERE s.id = r.id) AS estimator_superseded,
                EXISTS (SELECT 1 FROM model_dependency_generations g
                        WHERE g.kind = 'realization_revision' AND g.target = r.id
                          AND g.generation > 0) AS invalidated
         FROM model_realization_revisions r WHERE r.id = ?",
    )
    .bind(id.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let subject_key: String = row.try_get("subject_key")?;
    let subject = parse_subject(&subject_key)?;
    let ModelSubject::BodyRealization { realization } = subject else {
        return Err(StoreError::InvalidInput(
            "realization revision subject is not a body realization".to_owned(),
        ));
    };
    let version: i64 = row.try_get("version")?;
    let target = FamilyTargetId {
        family: look_id(&row.try_get::<String, _>("family")?)?,
        version: TargetVersion::new(
            u32::try_from(row.try_get::<i64, _>("target_version")?).unwrap_or(0),
        )
        .ok_or_else(|| StoreError::InvalidInput("invalid target version".to_owned()))?,
    };
    let version = RealizationVersion::new(u32::try_from(version).unwrap_or(0))
        .ok_or_else(|| StoreError::InvalidInput("invalid realization version".to_owned()))?;
    let body_state_version = BodyStateVersion::new(
        u32::try_from(row.try_get::<i64, _>("body_state_version")?).unwrap_or(0),
    )
    .ok_or_else(|| StoreError::InvalidInput("invalid body state version".to_owned()))?;
    let status = RealizationStatus::parse(row.try_get::<String, _>("status")?.as_str())?;
    let safety = CandidateSafety {
        numerical: SafetyCheck::parse(row.try_get::<String, _>("numerical")?.as_str())?,
        release_gates: SafetyCheck::parse(row.try_get::<String, _>("release_gates")?.as_str())?,
    };
    let artifacts = public_artifacts(conn, "realization_revision", id.as_str()).await?;
    let dependencies = dependencies(conn, "realization_revision", id.as_str()).await?;
    Ok(Some(StoredRealizationRevision {
        id: id.clone(),
        subject: realization,
        version,
        target,
        estimator: RealizationEstimator::parse(row.try_get::<&str, _>("estimator")?)?,
        estimator_superseded: row.try_get("estimator_superseded")?,
        invalidated: row.try_get("invalidated")?,
        body_state_version,
        input_transform_version: u32::try_from(row.try_get::<i64, _>("input_transform_version")?)
            .unwrap_or(0),
        realization_params_version: u32::try_from(
            row.try_get::<i64, _>("realization_params_version")?,
        )
        .unwrap_or(0),
        control_response_version: u32::try_from(row.try_get::<i64, _>("control_response_version")?)
            .unwrap_or(0),
        clip_k: row.try_get("clip_k")?,
        fit_sample_counts: row
            .try_get::<Option<&str>, _>("fit_sample_counts")?
            .map(serde_json::from_str)
            .transpose()?,
        status,
        safety,
        artifacts,
        dependencies,
    }))
}

async fn insert_artifact(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
    artifact: ArtifactBinding,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_artifact_bindings
         (owner_kind, owner_id, artifact_sha256, role, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(owner_kind)
    .bind(owner_id)
    .bind(artifact.sha256.to_hex())
    .bind(artifact.role.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

async fn artifacts_all(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
) -> Result<Vec<ArtifactBinding>> {
    let rows = sqlx::query(
        "SELECT artifact_sha256, role FROM model_artifact_bindings
         WHERE owner_kind = ? AND owner_id = ?
         ORDER BY role, artifact_sha256",
    )
    .bind(owner_kind)
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(ArtifactBinding {
                sha256: Sha256Hex::parse(&row.try_get::<String, _>("artifact_sha256")?)
                    .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                role: ArtifactRole::parse(row.try_get::<String, _>("role")?.as_str())?,
            })
        })
        .collect()
}

pub async fn artifacts(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
) -> Result<Vec<ArtifactBinding>> {
    artifacts_all(conn, owner_kind, owner_id).await
}

pub async fn record_pinned_fit_inputs(
    conn: &mut SqliteConnection,
    target: &FamilyTargetId,
    sha256: Sha256Hex,
    now: i64,
) -> Result<()> {
    insert_artifact(
        conn,
        "family_target",
        &target.to_key(),
        ArtifactBinding {
            sha256,
            role: ArtifactRole::PinnedFitInputs,
        },
        now,
    )
    .await?;
    if pinned_fit_inputs(conn, target).await? != Some(sha256) {
        return Err(StoreError::InvalidInput(
            "family version already binds different pinned fit inputs".to_owned(),
        ));
    }
    Ok(())
}

pub async fn pinned_fit_inputs(
    conn: &mut SqliteConnection,
    target: &FamilyTargetId,
) -> Result<Option<Sha256Hex>> {
    let hash: Option<String> = sqlx::query_scalar(
        "SELECT artifact_sha256 FROM model_artifact_bindings
         WHERE owner_kind = 'family_target' AND owner_id = ? AND role = ?",
    )
    .bind(target.to_key())
    .bind(ArtifactRole::PinnedFitInputs.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    hash.map(|hash| {
        Sha256Hex::parse(&hash).map_err(|error| StoreError::InvalidInput(error.to_string()))
    })
    .transpose()
}

async fn artifacts_with_visibility(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
    visibility: ArtifactVisibility,
) -> Result<Vec<ArtifactBinding>> {
    Ok(artifacts_all(conn, owner_kind, owner_id)
        .await?
        .into_iter()
        .filter(|artifact| artifact.role.visibility() == visibility)
        .collect())
}

async fn public_artifacts(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
) -> Result<Vec<ArtifactBinding>> {
    artifacts_with_visibility(conn, owner_kind, owner_id, ArtifactVisibility::Public).await
}

pub async fn private_artifact_hashes(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
) -> Result<Vec<Sha256Hex>> {
    Ok(
        artifacts_with_visibility(conn, owner_kind, owner_id, ArtifactVisibility::Private)
            .await?
            .into_iter()
            .map(|artifact| artifact.sha256)
            .collect(),
    )
}

async fn insert_dependency_edges(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
    dependencies: &[DependencyRef],
    now: i64,
) -> Result<()> {
    insert_dependency_edges_internal(conn, owner_kind, owner_id, dependencies, now, false).await
}

async fn insert_dependency_edges_internal(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
    dependencies: &[DependencyRef],
    now: i64,
    allow_revoked: bool,
) -> Result<()> {
    for dependency in dependencies {
        if !allow_revoked && revoked_dependency(conn, dependency).await? {
            return Err(StoreError::RevokedDependency {
                dependency: dependency.clone(),
            });
        }
        let generation = register_dependency(conn, dependency, now).await?;
        sqlx::query(
            "INSERT INTO model_dependencies
             (owner_kind, owner_id, kind, target, required, generation)
             VALUES (?, ?, ?, ?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(owner_kind)
        .bind(owner_id)
        .bind(dependency.kind.as_str())
        .bind(dependency.target.as_str())
        .bind(if dependency.required { 1 } else { 0 })
        .bind(i64::try_from(generation).unwrap_or(i64::MAX))
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

pub async fn dependencies(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
) -> Result<Vec<DependencyRef>> {
    let rows = sqlx::query(
        "SELECT kind, target, required FROM model_dependencies
         WHERE owner_kind = ? AND owner_id = ?
         ORDER BY kind, target",
    )
    .bind(owner_kind)
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(DependencyRef {
                kind: DependencyKind::parse(row.try_get::<String, _>("kind")?.as_str())?,
                target: DependencyTarget::new(row.try_get::<String, _>("target")?)?,
                required: row.try_get::<i64, _>("required")? != 0,
            })
        })
        .collect()
}

pub async fn register_dependency(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
    now: i64,
) -> Result<u64> {
    sqlx::query(
        "INSERT INTO model_dependency_generations
         (kind, target, generation, reason, updated_at)
         VALUES (?, ?, 0, NULL, ?)
         ON CONFLICT (kind, target) DO NOTHING",
    )
    .bind(dependency.kind.as_str())
    .bind(dependency.target.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let generation: i64 = sqlx::query_scalar(
        "SELECT generation FROM model_dependency_generations WHERE kind = ? AND target = ?",
    )
    .bind(dependency.kind.as_str())
    .bind(dependency.target.as_str())
    .fetch_one(&mut *conn)
    .await?;
    Ok(u64::try_from(generation).unwrap_or(0))
}

pub async fn dependency_generation(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
) -> Result<Option<u64>> {
    let generation: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM model_dependency_generations WHERE kind = ? AND target = ?",
    )
    .bind(dependency.kind.as_str())
    .bind(dependency.target.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(generation.and_then(|value| u64::try_from(value).ok()))
}

async fn revoked_dependency(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_revoked_dependencies WHERE kind = ? AND target = ?",
    )
    .bind(dependency.kind.as_str())
    .bind(dependency.target.as_str())
    .fetch_one(&mut *conn)
    .await?;
    Ok(count > 0)
}

pub async fn revocation_reason(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
) -> Result<Option<InvalidationReason>> {
    let reason: Option<String> = sqlx::query_scalar(
        "SELECT reason FROM model_revoked_dependencies WHERE kind = ? AND target = ?",
    )
    .bind(dependency.kind.as_str())
    .bind(dependency.target.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(reason
        .map(|reason| InvalidationReason::parse(&reason))
        .transpose()?)
}

/// Registers any missing generation and returns the snapshot in the caller's
/// transaction.
pub async fn observe_dependency_snapshot(
    conn: &mut SqliteConnection,
    dependencies: &[DependencyRef],
    now: i64,
) -> Result<Vec<DependencyGeneration>> {
    for dependency in dependencies {
        if revoked_dependency(conn, dependency).await? {
            return Err(StoreError::RevokedDependency {
                dependency: dependency.clone(),
            });
        }
        register_dependency(conn, dependency, now).await?;
    }
    dependency_snapshot(conn, dependencies).await
}

pub async fn dependency_snapshot(
    conn: &mut SqliteConnection,
    dependencies: &[DependencyRef],
) -> Result<Vec<DependencyGeneration>> {
    let mut seen = BTreeSet::new();
    let mut snapshot = Vec::new();
    for dependency in dependencies {
        if !seen.insert((dependency.kind, dependency.target.clone())) {
            continue;
        }
        if revoked_dependency(conn, dependency).await? {
            return Err(StoreError::RevokedDependency {
                dependency: dependency.clone(),
            });
        }
        let generation = dependency_generation(conn, dependency)
            .await?
            .ok_or_else(|| StoreError::UnregisteredDependency {
                dependency: dependency.clone(),
            })?;
        snapshot.push(DependencyGeneration {
            dependency: dependency.clone(),
            generation,
        });
    }
    Ok(snapshot)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NumericalSources {
    pub fitter: SourceRef,
    pub evaluator: SourceRef,
    pub model: SourceRef,
}

impl NumericalSources {
    pub fn dependencies(&self) -> Vec<DependencyRef> {
        [&self.fitter, &self.evaluator, &self.model]
            .into_iter()
            .map(|source| {
                DependencyRef::required(
                    DependencyKind::ModelSource,
                    DependencyTarget::model_source(source),
                )
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceActivation {
    pub previous: Option<NumericalSources>,
    pub current: NumericalSources,
    pub generation: u64,
}

/// Records `sources` as active. Versions built under the previous sources stay valid and
/// selected; their subjects get pending work so refit and reassessment run under `sources`.
pub async fn sync_active_numerical_sources(
    conn: &mut SqliteConnection,
    sources: &NumericalSources,
    now: i64,
) -> Result<SourceActivation> {
    let row: Option<(String, String, String, i64)> = sqlx::query_as(
        "SELECT fitter, evaluator, model, activated_generation
         FROM model_active_numerical_sources WHERE id = 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let current = sources.clone();
    for dependency in current.dependencies() {
        register_dependency(conn, &dependency, now).await?;
    }
    let Some((fitter, evaluator, model, generation)) = row else {
        sqlx::query(
            "INSERT INTO model_active_numerical_sources
             (id, fitter, evaluator, model, activated_generation, activated_at)
             VALUES (1, ?, ?, ?, 1, ?)",
        )
        .bind(current.fitter.as_str())
        .bind(current.evaluator.as_str())
        .bind(current.model.as_str())
        .bind(now)
        .execute(&mut *conn)
        .await?;
        return Ok(SourceActivation {
            previous: None,
            current,
            generation: 1,
        });
    };
    let previous = NumericalSources {
        fitter: SourceRef::new(fitter)?,
        evaluator: SourceRef::new(evaluator)?,
        model: SourceRef::new(model)?,
    };
    let generation = u64::try_from(generation).unwrap_or(1);
    if previous == current {
        return Ok(SourceActivation {
            previous: Some(previous),
            current,
            generation,
        });
    }
    let current_targets: BTreeSet<DependencyTarget> = current
        .dependencies()
        .into_iter()
        .map(|dependency| dependency.target)
        .collect();
    for dependency in previous.dependencies() {
        if !current_targets.contains(&dependency.target) {
            invalidate(
                conn,
                &dependency,
                InvalidationReason::ModelSourceChange,
                now,
            )
            .await?;
        }
    }
    let next = generation.saturating_add(1);
    sqlx::query(
        "UPDATE model_active_numerical_sources
         SET fitter = ?, evaluator = ?, model = ?, activated_generation = ?, activated_at = ?
         WHERE id = 1",
    )
    .bind(current.fitter.as_str())
    .bind(current.evaluator.as_str())
    .bind(current.model.as_str())
    .bind(i64::try_from(next).unwrap_or(i64::MAX))
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(SourceActivation {
        previous: Some(previous),
        current,
        generation: next,
    })
}

/// Subjects whose reports, realization revisions or family heads require `dependency`.
async fn dependent_subjects(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
    include_historical_heads: bool,
) -> Result<BTreeSet<String>> {
    let mut subjects: BTreeSet<String> = sqlx::query_scalar(
        "SELECT r.subject_key FROM model_dependencies d
         JOIN model_reports r ON d.owner_kind = 'report' AND d.owner_id = r.id
         WHERE d.kind = ?1 AND d.target = ?2 AND d.required = 1
         UNION
         SELECT v.subject_key FROM model_dependencies d
         JOIN model_realization_revisions v
           ON d.owner_kind = 'realization_revision' AND d.owner_id = v.id
         WHERE d.kind = ?1 AND d.target = ?2 AND d.required = 1",
    )
    .bind(dependency.kind.as_str())
    .bind(dependency.target.as_str())
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    let families: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT substr(d.owner_id, 1, instr(d.owner_id, '@') - 1)
         FROM model_dependencies d
         WHERE d.owner_kind = 'family_head' AND d.kind = ? AND d.target = ? AND d.required = 1
           AND (? OR EXISTS (
               SELECT 1 FROM model_family_heads h
               WHERE d.owner_id = h.family || '@' || h.head_version
           ))",
    )
    .bind(dependency.kind.as_str())
    .bind(dependency.target.as_str())
    .bind(include_historical_heads)
    .fetch_all(&mut *conn)
    .await?;
    for family in families {
        subjects.insert(
            SubjectKey::for_family(&look_id(&family)?)
                .as_str()
                .to_owned(),
        );
    }
    Ok(subjects)
}

pub async fn sync_active_numerical_sources_fenced(
    pool: &SqlitePool,
    sources: &NumericalSources,
    now: i64,
) -> Result<SourceActivation> {
    let mut tx = begin_immediate(pool).await?;
    let activation = sync_active_numerical_sources(&mut tx, sources, now).await?;
    tx.commit().await?;
    Ok(activation)
}

async fn sources_current(conn: &mut SqliteConnection, sources: &NumericalSources) -> Result<bool> {
    let row: Option<(String, String, String)> = sqlx::query_as(
        "SELECT fitter, evaluator, model FROM model_active_numerical_sources WHERE id = 1",
    )
    .fetch_optional(&mut *conn)
    .await?;
    let Some((fitter, evaluator, model)) = row else {
        return Ok(true);
    };
    Ok(fitter == sources.fitter.as_str()
        && evaluator == sources.evaluator.as_str()
        && model == sources.model.as_str())
}

pub async fn numerical_sources_current(
    conn: &mut SqliteConnection,
    sources: &NumericalSources,
) -> Result<bool> {
    sources_current(conn, sources).await
}

async fn anchor_matches(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    expected: Option<u32>,
) -> Result<bool> {
    let state = subject_state(conn, subject).await?;
    Ok(state.and_then(|state| state.anchor_revision) == expected)
}

fn snapshot_map(
    snapshot: &[DependencyGeneration],
) -> BTreeMap<(DependencyKind, DependencyTarget), u64> {
    snapshot
        .iter()
        .map(|entry| {
            (
                (entry.dependency.kind, entry.dependency.target.clone()),
                entry.generation,
            )
        })
        .collect()
}

async fn verify_owner_snapshot(
    conn: &mut SqliteConnection,
    owner_kind: &str,
    owner_id: &str,
    snapshot: &[DependencyGeneration],
) -> Result<Option<SelectionRejection>> {
    let rows = sqlx::query(
        "SELECT d.kind, d.target, d.generation, g.generation AS current
         FROM model_dependencies d
         LEFT JOIN model_dependency_generations g
                ON g.kind = d.kind AND g.target = d.target
         WHERE d.owner_kind = ? AND d.owner_id = ? AND d.required = 1",
    )
    .bind(owner_kind)
    .bind(owner_id)
    .fetch_all(&mut *conn)
    .await?;
    let expected = snapshot_map(snapshot);
    for row in &rows {
        let dependency = DependencyRef::required(
            DependencyKind::parse(row.try_get::<String, _>("kind")?.as_str())?,
            DependencyTarget::new(row.try_get::<String, _>("target")?)?,
        );
        if revoked_dependency(conn, &dependency).await? {
            return Ok(Some(SelectionRejection::RevokedDependency(dependency)));
        }
        let recorded: i64 = row.try_get("generation")?;
        let current: Option<i64> = row.try_get("current")?;
        let Some(current) = current else {
            return Ok(Some(SelectionRejection::DependencyUnregistered(dependency)));
        };
        if current != recorded {
            return Ok(Some(SelectionRejection::DependencyAdvanced(dependency)));
        }
        let Some(observed) = expected.get(&(dependency.kind, dependency.target.clone())) else {
            return Ok(Some(SelectionRejection::DependencyUnregistered(dependency)));
        };
        if *observed != u64::try_from(current).unwrap_or(0) {
            return Ok(Some(SelectionRejection::DependencyAdvanced(dependency)));
        }
    }
    Ok(None)
}

async fn verify_dependency_snapshot(
    conn: &mut SqliteConnection,
    dependencies: &[DependencyRef],
    snapshot: &[DependencyGeneration],
) -> Result<Option<SelectionRejection>> {
    let expected = snapshot_map(snapshot);
    for dependency in dependencies.iter().filter(|dependency| dependency.required) {
        let Some(observed) = expected.get(&(dependency.kind, dependency.target.clone())) else {
            return Ok(Some(SelectionRejection::DependencyUnregistered(
                dependency.clone(),
            )));
        };
        let Some(current) = dependency_generation(conn, dependency).await? else {
            return Ok(Some(SelectionRejection::DependencyUnregistered(
                dependency.clone(),
            )));
        };
        if current != *observed {
            return Ok(Some(SelectionRejection::DependencyAdvanced(
                dependency.clone(),
            )));
        }
    }
    Ok(None)
}

/// The lease, numerical sources and accepted evidence snapshot are still current.
pub async fn execution_current(
    conn: &mut SqliteConnection,
    lease: JobLease<'_>,
    sources: &NumericalSources,
    dependencies: &[DependencyRef],
    snapshot: &[DependencyGeneration],
) -> Result<bool> {
    if !lease_valid(&mut *conn, lease).await? {
        return Ok(false);
    }
    if !sources_current(&mut *conn, sources).await? {
        return Ok(false);
    }
    Ok(
        verify_dependency_snapshot(&mut *conn, dependencies, snapshot)
            .await?
            .is_none(),
    )
}

async fn report_invalidated(conn: &mut SqliteConnection, id: &ModelReportId) -> Result<bool> {
    let generation: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM model_dependency_generations WHERE kind = ? AND target = ?",
    )
    .bind(DependencyKind::Report.as_str())
    .bind(id.to_hex())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(generation.unwrap_or(0) > 0)
}

async fn revision_invalidated(
    conn: &mut SqliteConnection,
    id: &RealizationRevisionId,
) -> Result<bool> {
    let generation: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM model_dependency_generations WHERE kind = ? AND target = ?",
    )
    .bind(DependencyKind::RealizationRevision.as_str())
    .bind(id.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(generation.unwrap_or(0) > 0)
}

async fn bundle_invalidated(
    conn: &mut SqliteConnection,
    id: &MatchBundleRevisionId,
) -> Result<bool> {
    let generation: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM model_dependency_generations WHERE kind = ? AND target = ?",
    )
    .bind(DependencyKind::BundleRevision.as_str())
    .bind(id.to_hex())
    .fetch_optional(&mut *conn)
    .await?;
    if generation.unwrap_or(0) > 0 {
        return Ok(true);
    }
    let realizations: Vec<String> = sqlx::query_scalar(
        "SELECT realization_id FROM model_bundle_revision_realizations WHERE bundle_id = ?",
    )
    .bind(id.to_hex())
    .fetch_all(&mut *conn)
    .await?;
    for realization in realizations {
        let realization = RealizationRevisionId::new(realization)?;
        if revision_invalidated(conn, &realization).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportUse {
    Served,
    Commit,
}

/// The report still backs served assertions: none of its dependencies was withdrawn.
/// Reinterpreted dependencies leave it applicable; new commits use [`report_current`].
pub async fn report_applicable(conn: &mut SqliteConnection, id: &ModelReportId) -> Result<bool> {
    report_holds(conn, id, ReportUse::Served).await
}

/// Every dependency is current, and any controls report uses the current unaided protocol.
pub async fn report_current(conn: &mut SqliteConnection, id: &ModelReportId) -> Result<bool> {
    report_holds(conn, id, ReportUse::Commit).await
}

async fn report_holds(
    conn: &mut SqliteConnection,
    id: &ModelReportId,
    use_: ReportUse,
) -> Result<bool> {
    let row = sqlx::query("SELECT capability, rule_revision FROM model_reports WHERE id = ?")
        .bind(id.to_hex())
        .fetch_optional(&mut *conn)
        .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    if use_ == ReportUse::Commit
        && row.try_get::<&str, _>("capability")?
            == QualificationCapability::ControlsMatching.as_str()
        && row.try_get::<&str, _>("rule_revision")?
            != looklab_schema::CONTROLS_MATCHING_UNAIDED_RULE
    {
        return Ok(false);
    }
    if report_invalidated(conn, id).await? {
        return Ok(false);
    }
    let rows = sqlx::query(
        "SELECT d.kind, d.target, d.generation, g.generation AS current, g.reason
         FROM model_dependencies d
         LEFT JOIN model_dependency_generations g
                ON g.kind = d.kind AND g.target = d.target
         WHERE d.owner_kind = 'report' AND d.owner_id = ? AND d.required = 1",
    )
    .bind(id.to_hex())
    .fetch_all(&mut *conn)
    .await?;
    let mut evidence = None;
    for row in &rows {
        let recorded: i64 = row.try_get("generation")?;
        let current: Option<i64> = row.try_get("current")?;
        let dependency = DependencyRef::required(
            DependencyKind::parse(row.try_get::<String, _>("kind")?.as_str())?,
            DependencyTarget::new(row.try_get::<String, _>("target")?)?,
        );
        let revocation = revocation_reason(conn, &dependency).await?;
        let change = row
            .try_get::<Option<String>, _>("reason")?
            .as_deref()
            .map(InvalidationReason::parse)
            .transpose()?;
        if use_ == ReportUse::Served
            && revocation
                .or(change)
                .is_some_and(|reason| retained_calibration_evidence(dependency.kind, reason))
        {
            if evidence.is_none() {
                evidence = Some(report_evidence(conn, id).await?.unwrap_or_default());
            }
            if evidence.as_ref().is_some_and(|evidence| {
                evidence.is_training_only(dependency.kind, &dependency.target)
            }) {
                continue;
            }
        }
        if current != Some(recorded)
            && (use_ == ReportUse::Commit
                || current.is_none()
                || change.is_none_or(InvalidationReason::withdraws))
        {
            return Ok(false);
        }
        if revocation.is_some_and(|reason| use_ == ReportUse::Commit || reason.withdraws()) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub async fn insert_report(
    conn: &mut SqliteConnection,
    report: &ModelReport,
    dependencies: &[DependencyRef],
    artifacts: &[ArtifactBinding],
    evidence: &EvidenceMembership,
    now: i64,
) -> Result<ModelReportId> {
    let mut edges = dependencies.to_vec();
    match &report.candidate {
        ModelVersionId::SharedFamily { target } => {
            let dependency = DependencyRef::required(
                DependencyKind::FamilyVersion,
                DependencyTarget::family_version(target),
            );
            if !edges.contains(&dependency) {
                edges.push(dependency);
            }
        }
        ModelVersionId::BodyRealization { realization } => {
            let revision = RealizationRevisionId::for_version(realization);
            let dependency = DependencyRef::required(
                DependencyKind::RealizationRevision,
                DependencyTarget::realization_revision(&revision),
            );
            if !edges.contains(&dependency) {
                edges.push(dependency);
            }
            let dependency = DependencyRef::required(
                DependencyKind::FamilyVersion,
                DependencyTarget::family_version(&realization.target),
            );
            if !edges.contains(&dependency) {
                edges.push(dependency);
            }
        }
    }
    report.validate(&edges)?;
    let report_sources = NumericalSources {
        fitter: report.provenance.fitter.clone(),
        evaluator: report.provenance.evaluator.clone(),
        model: report.provenance.model.clone(),
    };
    if !sources_current(conn, &report_sources).await? {
        return Err(StoreError::SupersededSources);
    }
    register_subject(conn, &report.subject, now).await?;
    let public = report.semantic_id(dependencies);
    let mut hasher = Sha256::new();
    hasher.update(public.digest().as_bytes());
    hasher.update(evidence.digest().as_bytes());
    let id = ModelReportId::from_digest(hasher.finalize().into());
    let (candidate_kind, candidate_id, candidate_target, candidate_version) =
        match &report.candidate {
            ModelVersionId::SharedFamily { target } => (
                ModelVersionKind::SharedFamily.as_str(),
                target.to_key(),
                target.to_key(),
                i64::from(target.version.get()),
            ),
            ModelVersionId::BodyRealization { realization } => (
                ModelVersionKind::BodyRealization.as_str(),
                RealizationRevisionId::for_version(realization).to_string(),
                realization.target.to_key(),
                i64::from(realization.version.get()),
            ),
        };
    let inserted = sqlx::query(
        "INSERT INTO model_reports
         (id, subject_key, candidate_kind, candidate_id, candidate_target, candidate_version,
          capability, scope_key, scope, rule_revision, fitter, evaluator, model, probe_set,
          effective_options, partition_policy, assessment_seeds, evidence_membership, outcome,
          metrics, supported_mask, limitations, evidence_requests, created_at, native_discrepancy)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id.to_hex())
    .bind(report.subject.key().as_str())
    .bind(candidate_kind)
    .bind(candidate_id)
    .bind(candidate_target)
    .bind(candidate_version)
    .bind(report.capability.as_str())
    .bind(report.scope.key().as_str())
    .bind(serde_json::to_string(&report.scope)?)
    .bind(report.provenance.rule_revision.as_str())
    .bind(report.provenance.fitter.as_str())
    .bind(report.provenance.evaluator.as_str())
    .bind(report.provenance.model.as_str())
    .bind(report.provenance.probe_set.as_str())
    .bind(report.provenance.effective_options.to_hex())
    .bind(report.provenance.partition_policy.to_hex())
    .bind(serde_json::to_string(&report.provenance.assessment_seeds)?)
    .bind(serde_json::to_string(evidence)?)
    .bind(report.outcome.as_str())
    .bind(serde_json::to_string(&report.metrics)?)
    .bind(serde_json::to_string(&report.supported_mask)?)
    .bind(serde_json::to_string(&report.limitations)?)
    .bind(serde_json::to_string(&report.evidence_requests)?)
    .bind(now)
    .bind(serde_json::to_string(&report.native_discrepancy)?)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Ok(id);
    }
    for artifact in artifacts {
        insert_artifact(conn, "report", &id.to_hex(), *artifact, now).await?;
    }
    insert_dependency_edges(conn, "report", &id.to_hex(), &edges, now).await?;
    bump_publication(conn).await?;
    Ok(id)
}

pub async fn report(
    conn: &mut SqliteConnection,
    id: &ModelReportId,
) -> Result<Option<StoredReport>> {
    let row = sqlx::query(
        "SELECT subject_key, candidate_kind, candidate_id, candidate_target, candidate_version,
                capability, scope, rule_revision, fitter, evaluator, model, probe_set,
                effective_options, partition_policy, assessment_seeds, outcome, metrics,
                supported_mask, limitations, evidence_requests, native_discrepancy
         FROM model_reports WHERE id = ?",
    )
    .bind(id.to_hex())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let subject_key: String = row.try_get("subject_key")?;
    let subject = parse_subject(&subject_key)?;
    let candidate = candidate_from_columns(
        &row.try_get::<String, _>("candidate_kind")?,
        &row.try_get::<String, _>("candidate_id")?,
        &row.try_get::<String, _>("candidate_target")?,
        row.try_get("candidate_version")?,
        &subject_key,
    )?;
    let report = ModelReport {
        subject,
        candidate,
        capability: QualificationCapability::parse(
            row.try_get::<String, _>("capability")?.as_str(),
        )?,
        scope: serde_json::from_str(&row.try_get::<String, _>("scope")?)?,
        provenance: looklab_schema::ReportProvenance {
            rule_revision: looklab_schema::RuleRevision::new(
                row.try_get::<String, _>("rule_revision")?,
            )?,
            fitter: looklab_schema::SourceRef::new(row.try_get::<String, _>("fitter")?)?,
            evaluator: looklab_schema::SourceRef::new(row.try_get::<String, _>("evaluator")?)?,
            model: looklab_schema::SourceRef::new(row.try_get::<String, _>("model")?)?,
            probe_set: ProbeSetId::new(row.try_get::<String, _>("probe_set")?)?,
            effective_options: Sha256Hex::parse(&row.try_get::<String, _>("effective_options")?)
                .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
            partition_policy: Sha256Hex::parse(&row.try_get::<String, _>("partition_policy")?)
                .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
            assessment_seeds: serde_json::from_str(&row.try_get::<String, _>("assessment_seeds")?)?,
        },
        outcome: AssessmentOutcome::parse(row.try_get::<String, _>("outcome")?.as_str())?,
        metrics: serde_json::from_str(&row.try_get::<String, _>("metrics")?)?,
        native_discrepancy: serde_json::from_str(&row.try_get::<String, _>("native_discrepancy")?)?,
        supported_mask: serde_json::from_str(&row.try_get::<String, _>("supported_mask")?)?,
        limitations: serde_json::from_str(&row.try_get::<String, _>("limitations")?)?,
        evidence_requests: serde_json::from_str(&row.try_get::<String, _>("evidence_requests")?)?,
    };
    Ok(Some(StoredReport {
        id: *id,
        report,
        dependencies: dependencies(conn, "report", &id.to_hex()).await?,
        artifacts: public_artifacts(conn, "report", &id.to_hex()).await?,
    }))
}

pub async fn report_evidence(
    conn: &mut SqliteConnection,
    id: &ModelReportId,
) -> Result<Option<EvidenceMembership>> {
    let evidence: Option<String> =
        sqlx::query_scalar("SELECT evidence_membership FROM model_reports WHERE id = ?")
            .bind(id.to_hex())
            .fetch_optional(&mut *conn)
            .await?;
    evidence
        .map(|evidence| serde_json::from_str(&evidence).map_err(StoreError::from))
        .transpose()
}

fn candidate_from_columns(
    kind: &str,
    _id: &str,
    target: &str,
    version: i64,
    subject_key: &str,
) -> Result<ModelVersionId> {
    let target = FamilyTargetId::parse(target)?;
    match ModelVersionKind::parse(kind)? {
        ModelVersionKind::SharedFamily => Ok(ModelVersionId::SharedFamily { target }),
        ModelVersionKind::BodyRealization => {
            let subject = parse_subject(subject_key)?;
            let ModelSubject::BodyRealization { realization } = subject else {
                return Err(StoreError::InvalidInput(
                    "realization candidate has a non-realization subject".to_owned(),
                ));
            };
            let version = RealizationVersion::new(u32::try_from(version).unwrap_or(0))
                .ok_or_else(|| StoreError::InvalidInput("invalid candidate version".to_owned()))?;
            Ok(ModelVersionId::BodyRealization {
                realization: looklab_schema::BodyRealizationVersionId {
                    realization,
                    version,
                    target,
                },
            })
        }
    }
}

#[derive(Debug, Clone)]
struct ReportHeader {
    subject_key: String,
    candidate_kind: String,
    candidate_id: String,
    candidate_target: String,
    candidate_version: i64,
    scope_key: String,
    capability: QualificationCapability,
    outcome: AssessmentOutcome,
}

async fn report_header(
    conn: &mut SqliteConnection,
    id: &ModelReportId,
) -> Result<Option<ReportHeader>> {
    let row = sqlx::query(
        "SELECT subject_key, candidate_kind, candidate_id, candidate_target, candidate_version,
                scope_key, capability, outcome
         FROM model_reports WHERE id = ?",
    )
    .bind(id.to_hex())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        Ok(ReportHeader {
            subject_key: row.try_get("subject_key")?,
            candidate_kind: row.try_get("candidate_kind")?,
            candidate_id: row.try_get("candidate_id")?,
            candidate_target: row.try_get("candidate_target")?,
            candidate_version: row.try_get("candidate_version")?,
            scope_key: row.try_get("scope_key")?,
            capability: QualificationCapability::parse(
                row.try_get::<String, _>("capability")?.as_str(),
            )?,
            outcome: AssessmentOutcome::parse(row.try_get::<String, _>("outcome")?.as_str())?,
        })
    })
    .transpose()
}

pub async fn insert_engine_prerequisite(
    conn: &mut SqliteConnection,
    prerequisite: &EnginePrerequisite,
    now: i64,
) -> Result<EnginePrerequisiteId> {
    prerequisite.validate()?;
    let id = prerequisite.id();
    let dependency = DependencyRef::required(
        DependencyKind::EngineQualification,
        DependencyTarget::engine_qualification(&id),
    );
    let generation = register_dependency(conn, &dependency, now).await?;
    sqlx::query(
        "INSERT INTO model_engine_prerequisites
         (engine, rule_revision, outcome, metrics, supported_mask, limitations, generation,
          recorded_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (engine, rule_revision) DO NOTHING",
    )
    .bind(id.engine.as_str())
    .bind(id.rule_revision.as_str())
    .bind(prerequisite.outcome.as_str())
    .bind(serde_json::to_string(&prerequisite.metrics)?)
    .bind(serde_json::to_string(&prerequisite.supported_mask)?)
    .bind(serde_json::to_string(&prerequisite.limitations)?)
    .bind(i64::try_from(generation).unwrap_or(i64::MAX))
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(id)
}

pub async fn engine_prerequisite(
    conn: &mut SqliteConnection,
    id: &EnginePrerequisiteId,
) -> Result<Option<EnginePrerequisite>> {
    let row = sqlx::query(
        "SELECT outcome, metrics, supported_mask, limitations
         FROM model_engine_prerequisites WHERE engine = ? AND rule_revision = ?",
    )
    .bind(id.engine.as_str())
    .bind(id.rule_revision.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        Ok(EnginePrerequisite {
            engine: id.engine.clone(),
            rule_revision: id.rule_revision.clone(),
            outcome: AssessmentOutcome::parse(row.try_get::<String, _>("outcome")?.as_str())?,
            metrics: serde_json::from_str(&row.try_get::<String, _>("metrics")?)?,
            supported_mask: serde_json::from_str(&row.try_get::<String, _>("supported_mask")?)?,
            limitations: serde_json::from_str(&row.try_get::<String, _>("limitations")?)?,
        })
    })
    .transpose()
}

pub async fn engine_prerequisite_applicable(
    conn: &mut SqliteConnection,
    id: &EnginePrerequisiteId,
) -> Result<Option<AssessmentOutcome>> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT outcome, generation FROM model_engine_prerequisites
         WHERE engine = ? AND rule_revision = ?",
    )
    .bind(id.engine.as_str())
    .bind(id.rule_revision.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((outcome, recorded)) = row else {
        return Ok(None);
    };
    let dependency = DependencyRef::required(
        DependencyKind::EngineQualification,
        DependencyTarget::engine_qualification(id),
    );
    let current = dependency_generation(conn, &dependency).await?;
    if current == u64::try_from(recorded).ok() {
        Ok(Some(AssessmentOutcome::parse(&outcome)?))
    } else {
        Ok(None)
    }
}

pub async fn fit_attempt(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<Option<FitAttempt>> {
    let row: Option<(String, i64, i64)> = sqlx::query_as(
        "SELECT states, consecutive, started_at FROM model_fit_attempts WHERE subject_key = ?",
    )
    .bind(subject.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|(states, consecutive, started_at)| {
        let states: BTreeMap<String, FitCheckpoint> = serde_json::from_str(&states)?;
        Ok(FitAttempt {
            states,
            consecutive: u32::try_from(consecutive).unwrap_or(u32::MAX),
            started_at,
        })
    })
    .transpose()
}

pub async fn record_fit_attempt(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    block: &str,
    state: Option<&FitCheckpoint>,
    now: i64,
) -> Result<u32> {
    let mut attempt = fit_attempt(conn, subject).await?.unwrap_or_default();
    if let Some(state) = state {
        attempt.states.insert(block.to_owned(), state.clone());
    }
    let consecutive = attempt.consecutive.saturating_add(1);
    let started_at = if attempt.consecutive == 0 {
        now
    } else {
        attempt.started_at
    };
    sqlx::query(
        "INSERT INTO model_fit_attempts (subject_key, states, consecutive, started_at, updated_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (subject_key) DO UPDATE
         SET states = excluded.states,
             consecutive = excluded.consecutive,
             started_at = excluded.started_at,
             updated_at = excluded.updated_at",
    )
    .bind(subject.as_str())
    .bind(serde_json::to_string(&attempt.states)?)
    .bind(i64::from(consecutive))
    .bind(started_at)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(consecutive)
}

pub async fn clear_fit_attempt(conn: &mut SqliteConnection, subject: &SubjectKey) -> Result<()> {
    sqlx::query("DELETE FROM model_fit_attempts WHERE subject_key = ?")
        .bind(subject.as_str())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn open_fit_hold(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    consecutive: u32,
    first_attempt: i64,
    last_attempt: i64,
    diagnostics: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_fit_holds
         (subject_key, consecutive, first_attempt, last_attempt, diagnostics, status)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (subject_key) DO UPDATE
         SET consecutive = excluded.consecutive,
             first_attempt = excluded.first_attempt,
             last_attempt = excluded.last_attempt,
             diagnostics = excluded.diagnostics,
             status = excluded.status",
    )
    .bind(subject.as_str())
    .bind(i64::from(consecutive))
    .bind(first_attempt)
    .bind(last_attempt)
    .bind(diagnostics)
    .bind(FitHoldStatus::Pending.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn resolve_fit_hold(conn: &mut SqliteConnection, subject: &SubjectKey) -> Result<()> {
    sqlx::query("UPDATE model_fit_holds SET status = ? WHERE subject_key = ? AND status = ?")
        .bind(FitHoldStatus::Resolved.as_str())
        .bind(subject.as_str())
        .bind(FitHoldStatus::Pending.as_str())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn pool_fingerprint(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT fingerprint FROM model_pool_state WHERE subject_key = ?")
            .bind(subject.as_str())
            .fetch_optional(&mut *conn)
            .await?,
    )
}

pub async fn record_pool_fingerprint(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    fingerprint: &str,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_pool_state (subject_key, fingerprint, updated_at)
         VALUES (?, ?, ?)
         ON CONFLICT (subject_key) DO UPDATE
         SET fingerprint = excluded.fingerprint, updated_at = excluded.updated_at",
    )
    .bind(subject.as_str())
    .bind(fingerprint)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn record_subject_revision(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    revision: u32,
    role: SubjectRevisionRole,
    artifact: Option<Sha256Hex>,
    native_warm_state: Option<Sha256Hex>,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_subject_revisions
         (subject_key, revision, role, artifact_sha256, native_warm_state_sha256, recorded_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(subject.as_str())
    .bind(i64::from(revision))
    .bind(role.as_str())
    .bind(artifact.map(Sha256Hex::to_hex))
    .bind(native_warm_state.map(Sha256Hex::to_hex))
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn subject_state(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<Option<SubjectState>> {
    let row = sqlx::query("SELECT anchor_revision FROM model_subject_state WHERE subject_key = ?")
        .bind(subject.as_str())
        .fetch_optional(&mut *conn)
        .await?;
    row.map(|row| {
        let anchor_revision: Option<i64> = row.try_get("anchor_revision")?;
        Ok(SubjectState {
            anchor_revision: anchor_revision.and_then(|value| u32::try_from(value).ok()),
        })
    })
    .transpose()
}

async fn ensure_subject_state(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_subject_state (subject_key, updated_at)
         VALUES (?, ?)
         ON CONFLICT (subject_key) DO NOTHING",
    )
    .bind(subject.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn set_subject_anchor(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    expected: Option<u32>,
    anchor: u32,
    now: i64,
) -> Result<bool> {
    ensure_subject_state(conn, subject, now).await?;
    let updated = sqlx::query(
        "UPDATE model_subject_state SET anchor_revision = ?, updated_at = ?
         WHERE subject_key = ? AND anchor_revision IS ?",
    )
    .bind(i64::from(anchor))
    .bind(now)
    .bind(subject.as_str())
    .bind(expected.map(i64::from))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(updated == 1)
}

pub async fn firmware_reference(
    conn: &mut SqliteConnection,
    realization: &BodyRealizationId,
) -> Result<Option<looklab_schema::FirmwareVersion>> {
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT firmware_version FROM model_firmware_reference_history
         WHERE subject_key = ? ORDER BY id DESC LIMIT 1",
    )
    .bind(SubjectKey::for_realization(realization).as_str())
    .fetch_optional(&mut *conn)
    .await?;
    stored
        .map(|version| version.parse::<looklab_schema::FirmwareVersion>())
        .transpose()
        .map_err(|error| StoreError::InvalidInput(error.to_string()))
}

#[derive(Debug, PartialEq, Eq)]
pub enum FirmwareReferenceBinding {
    Unchanged(Option<looklab_schema::FirmwareVersion>),
    Initial(looklab_schema::FirmwareVersion),
    Reanchored(looklab_schema::FirmwareVersion),
}

impl FirmwareReferenceBinding {
    pub fn into_version(self) -> Option<looklab_schema::FirmwareVersion> {
        match self {
            Self::Unchanged(reference) => reference,
            Self::Initial(reference) | Self::Reanchored(reference) => Some(reference),
        }
    }
}

/// What holds a subject's firmware reference (docs/02 §4.2): the subject's contributions at that
/// version, of any intent or state. Anything reversible holds it; only a withdrawn (and so
/// erased) or rejected contribution releases it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct FirmwareReferenceHold {
    pub holding: u64,
    pub withdrawn: u64,
    pub rejected: u64,
}

pub async fn firmware_reference_hold(
    conn: &mut SqliteConnection,
    realization: &BodyRealizationId,
    version: &looklab_schema::FirmwareVersion,
) -> Result<FirmwareReferenceHold> {
    let rows: Vec<(String, i64, i64, i64)> = sqlx::query_as(
        "SELECT c.firmware_version,
                SUM(c.status != 'withdrawn' AND r.contribution_id IS NULL),
                SUM(c.status = 'withdrawn'),
                SUM(c.status != 'withdrawn' AND r.contribution_id IS NOT NULL)
         FROM contributions AS c
         LEFT JOIN contribution_rejections AS r ON r.contribution_id = c.id
         WHERE c.body_id = ? AND c.sim_key = ?
         GROUP BY c.firmware_version",
    )
    .bind(realization.body.as_str())
    .bind(realization.native_sim.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let count = |value: i64| u64::try_from(value).unwrap_or(0);
    Ok(rows
        .into_iter()
        .filter(|(stored, ..)| {
            stored
                .parse::<looklab_schema::FirmwareVersion>()
                .is_ok_and(|stored| stored == *version)
        })
        .fold(
            FirmwareReferenceHold::default(),
            |hold, (_, holding, withdrawn, rejected)| FirmwareReferenceHold {
                holding: hold.holding + count(holding),
                withdrawn: hold.withdrawn + count(withdrawn),
                rejected: hold.rejected + count(rejected),
            },
        ))
}

/// The documented reference rule: most distinct eligible native captures, ties to the lowest
/// version, never `excluded`.
fn choose_firmware_reference<'a>(
    captures: &'a BTreeMap<looklab_schema::FirmwareVersion, usize>,
    excluded: Option<&looklab_schema::FirmwareVersion>,
) -> Option<(&'a looklab_schema::FirmwareVersion, usize)> {
    captures
        .iter()
        .filter(|(version, count)| **count > 0 && Some(*version) != excluded)
        .max_by(|(left_version, left_count), (right_version, right_count)| {
            left_count
                .cmp(right_count)
                .then_with(|| right_version.cmp(left_version))
        })
        .map(|(version, count)| (version, *count))
}

/// Who changed a reference, and why, for its history and audit rows.
enum ReferenceChange<'a> {
    Initial,
    Lost(FirmwareReferenceHold),
    Moderator {
        actor: &'a str,
        reason: &'a str,
        hold: FirmwareReferenceHold,
    },
}

#[allow(clippy::too_many_arguments)]
async fn record_firmware_reference(
    conn: &mut SqliteConnection,
    realization: &BodyRealizationId,
    previous: Option<&looklab_schema::FirmwareVersion>,
    reference: &looklab_schema::FirmwareVersion,
    count: usize,
    captures: &BTreeMap<looklab_schema::FirmwareVersion, usize>,
    change: ReferenceChange<'_>,
    now: i64,
) -> Result<()> {
    let subject = register_subject(
        conn,
        &ModelSubject::BodyRealization {
            realization: realization.clone(),
        },
        now,
    )
    .await?;
    let (reason, actor, stated, hold) = match change {
        ReferenceChange::Initial => ("initial_fit", None, None, None),
        ReferenceChange::Lost(hold) => (
            "reference_lost",
            Some("system"),
            Some("every contribution at the reference version was withdrawn or rejected"),
            Some(hold),
        ),
        ReferenceChange::Moderator {
            actor,
            reason,
            hold,
        } => ("moderator", Some(actor), Some(reason), Some(hold)),
    };
    let evidence = hold
        .map(|hold| {
            serde_json::to_string(&serde_json::json!({
                "captures": captures
                    .iter()
                    .map(|(version, count)| (version.as_str(), count))
                    .collect::<BTreeMap<_, _>>(),
                "reference_rows": hold,
            }))
        })
        .transpose()?;
    sqlx::query(
        "INSERT INTO model_firmware_reference_history
         (subject_key, firmware_version, native_captures, recorded_at, reason, previous_version,
          evidence)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(subject.as_str())
    .bind(reference.as_str())
    .bind(i64::try_from(count).map_err(|error| StoreError::InvalidInput(error.to_string()))?)
    .bind(now)
    .bind(reason)
    .bind(previous.map(|version| version.as_str()))
    .bind(evidence.as_deref())
    .execute(&mut *conn)
    .await?;
    if let (Some(actor), Some(previous), Some(stated)) = (actor, previous, stated) {
        crate::audit::insert_at(
            conn,
            crate::audit::AuditKind::FirmwareReferenceChange,
            &serde_json::json!({
                "event": "firmware_reference_change",
                "actor": actor,
                "subject": subject.as_str(),
                "body": realization.body.as_str(),
                "epoch": realization.epoch.get(),
                "native_sim": realization.native_sim.as_str(),
                "previous": previous.as_str(),
                "reference": reference.as_str(),
                "trigger": reason,
                "reason": stated,
                "evidence": evidence
                    .as_deref()
                    .map(serde_json::from_str::<serde_json::Value>)
                    .transpose()?,
            }),
            now,
        )
        .await?;
    }
    Ok(())
}

/// Select the reference in a write transaction (docs/02 §4.2). A stored reference is kept while
/// any contribution holds it; once none does, the documented rule chooses among the versions
/// with eligible native captures, and the change is audit-logged.
pub async fn bind_firmware_reference(
    conn: &mut SqliteConnection,
    realization: &BodyRealizationId,
    captures: &BTreeMap<looklab_schema::FirmwareVersion, usize>,
    now: i64,
) -> Result<FirmwareReferenceBinding> {
    let stored = firmware_reference(conn, realization).await?;
    let change = match &stored {
        Some(reference) if captures.get(reference).is_some_and(|count| *count > 0) => {
            return Ok(FirmwareReferenceBinding::Unchanged(stored));
        }
        Some(reference) => {
            let hold = firmware_reference_hold(conn, realization, reference).await?;
            if hold.holding > 0 {
                return Ok(FirmwareReferenceBinding::Unchanged(stored));
            }
            ReferenceChange::Lost(hold)
        }
        None => ReferenceChange::Initial,
    };
    let Some((version, count)) = choose_firmware_reference(captures, None) else {
        return Ok(FirmwareReferenceBinding::Unchanged(stored));
    };
    record_firmware_reference(
        conn,
        realization,
        stored.as_ref(),
        version,
        count,
        captures,
        change,
        now,
    )
    .await?;
    Ok(if stored.is_some() {
        FirmwareReferenceBinding::Reanchored(version.clone())
    } else {
        FirmwareReferenceBinding::Initial(version.clone())
    })
}

/// A moderator's re-anchor (docs/02 §4.2), in the caller's write transaction: the documented
/// rule chooses among the versions other than the current reference. `actor` is the moderator's
/// internal id or `cli`; the moderator supplies the reason, never the version.
///
/// # Errors
/// A subject without a reference, or no other version with eligible native captures.
pub async fn moderator_reanchor_firmware_reference(
    conn: &mut SqliteConnection,
    realization: &BodyRealizationId,
    captures: &BTreeMap<looklab_schema::FirmwareVersion, usize>,
    actor: &str,
    reason: &str,
    now: i64,
) -> Result<looklab_schema::FirmwareVersion> {
    let Some(previous) = firmware_reference(conn, realization).await? else {
        return Err(StoreError::InvalidInput(
            "the subject has no firmware reference".to_owned(),
        ));
    };
    let Some((version, count)) = choose_firmware_reference(captures, Some(&previous)) else {
        return Err(StoreError::InvalidInput(
            "no other firmware version has eligible native captures".to_owned(),
        ));
    };
    let hold = firmware_reference_hold(conn, realization, &previous).await?;
    record_firmware_reference(
        conn,
        realization,
        Some(&previous),
        version,
        count,
        captures,
        ReferenceChange::Moderator {
            actor,
            reason,
            hold,
        },
        now,
    )
    .await?;
    Ok(version.clone())
}

pub async fn family_head(
    conn: &mut SqliteConnection,
    family: &LookId,
) -> Result<Option<FamilyHead>> {
    let row = sqlx::query(
        "SELECT head_version, source_limited, numerical, release_gates, report_id,
                applicability, invalidated_reason
         FROM model_family_heads WHERE family = ?",
    )
    .bind(family.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        let version: i64 = row.try_get("head_version")?;
        let reason: Option<String> = row.try_get("invalidated_reason")?;
        Ok(FamilyHead {
            target: FamilyTargetId {
                family: family.clone(),
                version: TargetVersion::new(u32::try_from(version).unwrap_or(0))
                    .ok_or_else(|| StoreError::InvalidInput("invalid head version".to_owned()))?,
            },
            source_limited: row.try_get::<i64, _>("source_limited")? != 0,
            safety: CandidateSafety {
                numerical: SafetyCheck::parse(row.try_get::<String, _>("numerical")?.as_str())?,
                release_gates: SafetyCheck::parse(
                    row.try_get::<String, _>("release_gates")?.as_str(),
                )?,
            },
            report: row
                .try_get::<Option<String>, _>("report_id")?
                .map(|value| report_id(&value))
                .transpose()?,
            applicability: parse_applicability(
                row.try_get::<String, _>("applicability")?.as_str(),
                reason.as_deref(),
            )?,
        })
    })
    .transpose()
}

pub async fn family_target(
    conn: &mut SqliteConnection,
    family: &LookId,
) -> Result<Option<FamilyTargetId>> {
    Ok(family_head(conn, family).await?.map(|head| head.target))
}

pub async fn family_cross_body_qualified(
    conn: &mut SqliteConnection,
    family: &LookId,
) -> Result<bool> {
    let Some(head) = family_head(conn, family).await? else {
        return Ok(false);
    };
    if !head.applicability.is_current()
        || !target_published(conn, &head.target).await?
        || !target_currently_eligible(conn, &head.target).await?
        || !target_applicable(conn, &head.target).await?
    {
        return Ok(false);
    }
    let Some(report_id) = head.report else {
        return Ok(false);
    };
    let Some(stored) = report(conn, &report_id).await? else {
        return Ok(false);
    };
    Ok(matches!(stored.report.outcome, AssessmentOutcome::Pass)
        && stored.report.capability == QualificationCapability::CrossBodyAdmission
        && report_applicable(conn, &report_id).await?)
}

pub async fn record_cohort_revision(
    conn: &mut SqliteConnection,
    family: &LookId,
    role: CohortRole,
    basis: CohortBasis,
    digest: Sha256Hex,
    members: &[CohortMember],
    now: i64,
) -> Result<CohortRevision> {
    let next: i64 = sqlx::query_scalar(
        "SELECT COALESCE(MAX(revision), 0) + 1 FROM model_cohort_revisions WHERE family = ?",
    )
    .bind(family.as_str())
    .fetch_one(&mut *conn)
    .await?;
    let revision = CohortRevision::new(u32::try_from(next).unwrap_or(0))
        .ok_or_else(|| StoreError::InvalidInput("cohort revision overflow".to_owned()))?;
    sqlx::query(
        "INSERT INTO model_cohort_revisions (family, revision, role, digest, basis, recorded_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(family.as_str())
    .bind(i64::from(revision.get()))
    .bind(role.as_str())
    .bind(digest.to_hex())
    .bind(basis.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let mut seen = BTreeSet::new();
    for member in members {
        let member_key = cohort_member_key(member);
        if !seen.insert(member_key.clone()) {
            continue;
        }
        let (body, realization, scope, supported_mask, report) = match member {
            CohortMember::Seed { body } => (body.clone(), None, None, None, None),
            CohortMember::Admitted {
                realization,
                report,
                scope,
                supported_mask,
            } => (
                realization.realization.body.clone(),
                Some(realization),
                Some(scope),
                Some(supported_mask),
                Some(*report),
            ),
        };
        sqlx::query(
            "INSERT INTO model_family_cohort
             (family, cohort_revision, member_key, body, realization_epoch, realization_sim,
              realization_version, target, scope_key, scope, supported_mask, report_id)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(family.as_str())
        .bind(i64::from(revision.get()))
        .bind(member_key)
        .bind(body.as_str())
        .bind(realization.map(|realization| i64::from(realization.realization.epoch.get())))
        .bind(realization.map(|realization| realization.realization.native_sim.as_str()))
        .bind(realization.map(|realization| i64::from(realization.version.get())))
        .bind(realization.map(|realization| realization.target.to_key()))
        .bind(scope.map(|scope| scope.key()).map(|key| key.to_string()))
        .bind(
            scope
                .map(|scope| serde_json::to_string(scope.as_ref()))
                .transpose()?,
        )
        .bind(supported_mask.map(serde_json::to_string).transpose()?)
        .bind(report.map(ModelReportId::to_hex))
        .execute(&mut *conn)
        .await?;
    }
    Ok(revision)
}

pub async fn family_cohort(
    conn: &mut SqliteConnection,
    family: &LookId,
    role: CohortRole,
) -> Result<FamilyCohort> {
    let revision: Option<i64> = sqlx::query_scalar(
        "SELECT MAX(revision) FROM model_cohort_revisions WHERE family = ? AND role = ?",
    )
    .bind(family.as_str())
    .bind(role.as_str())
    .fetch_one(&mut *conn)
    .await?;
    let Some(revision) = revision else {
        return Ok(FamilyCohort {
            state: FamilyCohortState::Empty,
            report: None,
            members: Vec::new(),
        });
    };
    let rows = sqlx::query(
        "SELECT body, realization_epoch, realization_sim, realization_version, target,
                scope, supported_mask, report_id
         FROM model_family_cohort
         WHERE family = ? AND cohort_revision = ?
         ORDER BY member_key",
    )
    .bind(family.as_str())
    .bind(revision)
    .fetch_all(&mut *conn)
    .await?;
    let members: Vec<CohortMember> = rows
        .iter()
        .map(|row| {
            let body = body_id(&row.try_get::<String, _>("body")?)?;
            let epoch: Option<i64> = row.try_get("realization_epoch")?;
            let native_sim: Option<String> = row.try_get("realization_sim")?;
            let version: Option<i64> = row.try_get("realization_version")?;
            let target: Option<String> = row.try_get("target")?;
            let scope: Option<String> = row.try_get("scope")?;
            let supported_mask: Option<String> = row.try_get("supported_mask")?;
            let report: Option<String> = row.try_get("report_id")?;
            match (epoch, native_sim, version, target, scope, report) {
                (
                    Some(epoch),
                    Some(native_sim),
                    Some(version),
                    Some(target),
                    Some(scope),
                    Some(report),
                ) => Ok(CohortMember::Admitted {
                    realization: looklab_schema::BodyRealizationVersionId {
                        realization: BodyRealizationId {
                            body,
                            epoch: ControlEpochId::new(u32::try_from(epoch).unwrap_or(0)),
                            native_sim: SimKey::new(&native_sim)
                                .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                        },
                        version: RealizationVersion::new(u32::try_from(version).unwrap_or(0))
                            .ok_or_else(|| {
                                StoreError::InvalidInput(
                                    "invalid cohort realization version".to_owned(),
                                )
                            })?,
                        target: FamilyTargetId::parse(&target)?,
                    },
                    report: report_id(&report)?,
                    scope: serde_json::from_str(&scope)?,
                    supported_mask: serde_json::from_str(
                        &supported_mask.unwrap_or_else(|| "[]".to_owned()),
                    )?,
                }),
                _ => Ok(CohortMember::Seed { body }),
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let admission_report = if role == CohortRole::Admitted {
        let admission: Option<(String, i64)> = sqlx::query_as(
            "SELECT report_id, target_version FROM model_cohort_admissions
             WHERE family = ? AND cohort_revision = ?",
        )
        .bind(family.as_str())
        .bind(revision)
        .fetch_optional(&mut *conn)
        .await?;
        let Some((report_text, target_version)) = admission else {
            return Ok(FamilyCohort {
                state: FamilyCohortState::Inapplicable {
                    report: None,
                    reason: FamilyCohortInapplicable::MissingAdmission,
                },
                report: None,
                members: Vec::new(),
            });
        };
        let admission_report = report_id(&report_text)?;
        let Some(stored) = report(conn, &admission_report).await? else {
            return Ok(FamilyCohort {
                state: FamilyCohortState::Inapplicable {
                    report: Some(admission_report),
                    reason: FamilyCohortInapplicable::UnknownReport,
                },
                report: None,
                members: Vec::new(),
            });
        };
        let target = FamilyTargetId {
            family: family.clone(),
            version: TargetVersion::new(u32::try_from(target_version).unwrap_or(0)).ok_or_else(
                || StoreError::InvalidInput("invalid cohort admission target".to_owned()),
            )?,
        };
        let subject_matches = matches!(
            &stored.report.subject,
            ModelSubject::SharedFamily { family: subject } if subject == family
        );
        let candidate_matches = matches!(
            &stored.report.candidate,
            ModelVersionId::SharedFamily { target: candidate } if candidate == &target
        );
        if !subject_matches
            || !candidate_matches
            || stored.report.capability != QualificationCapability::CrossBodyAdmission
            || !matches!(stored.report.outcome, AssessmentOutcome::Pass)
        {
            return Ok(FamilyCohort {
                state: FamilyCohortState::Inapplicable {
                    report: Some(admission_report),
                    reason: FamilyCohortInapplicable::WrongBinding,
                },
                report: None,
                members: Vec::new(),
            });
        }
        if !report_applicable(conn, &admission_report).await? {
            return Ok(FamilyCohort {
                state: FamilyCohortState::Inapplicable {
                    report: Some(admission_report),
                    reason: FamilyCohortInapplicable::NotApplicable,
                },
                report: None,
                members: Vec::new(),
            });
        }
        if !engine_prerequisite_passes(conn, &admission_report).await? {
            return Ok(FamilyCohort {
                state: FamilyCohortState::Inapplicable {
                    report: Some(admission_report),
                    reason: FamilyCohortInapplicable::EnginePrerequisiteFailed,
                },
                report: None,
                members: Vec::new(),
            });
        }
        Some(admission_report)
    } else {
        None
    };
    Ok(FamilyCohort {
        state: FamilyCohortState::Current,
        report: admission_report,
        members,
    })
}

pub async fn record_family_cohort_member(
    conn: &mut SqliteConnection,
    family: &LookId,
    member: &CohortMember,
    role: CohortRole,
    now: i64,
) -> Result<CohortRevision> {
    if role == CohortRole::Admitted {
        return Err(StoreError::InvalidInput(
            "an admitted cohort revision is recorded by its admission report".to_owned(),
        ));
    }
    let mut members = family_cohort(conn, family, role).await?.members;
    let key = cohort_member_key(member);
    if !members
        .iter()
        .any(|existing| cohort_member_key(existing) == key)
    {
        members.push(member.clone());
    }
    let digest = cohort_digest(&members);
    let basis = match role {
        CohortRole::Seed => CohortBasis::SeedEvidence,
        CohortRole::Admitted => CohortBasis::CrossBodyAdmission,
    };
    record_cohort_revision(conn, family, role, basis, digest, &members, now).await
}

fn cohort_member_key(member: &CohortMember) -> String {
    serde_json::to_string(member).expect("a cohort member has no unserializable value")
}

fn cohort_digest(members: &[CohortMember]) -> Sha256Hex {
    let mut keys: Vec<String> = members.iter().map(cohort_member_key).collect();
    keys.sort_unstable();
    keys.dedup();
    let mut hasher = Sha256::new();
    for key in keys {
        hasher.update(key.as_bytes());
        hasher.update([0]);
    }
    Sha256Hex::from_bytes(hasher.finalize().into())
}

async fn engine_prerequisite_passes(
    conn: &mut SqliteConnection,
    report: &ModelReportId,
) -> Result<bool> {
    for dependency in dependencies(conn, "report", &report.to_hex()).await? {
        if dependency.kind != DependencyKind::EngineQualification {
            continue;
        }
        let Some((engine, rule)) = dependency.target.as_str().rsplit_once('@') else {
            continue;
        };
        let id = EnginePrerequisiteId {
            engine: SourceRef::new(engine)?,
            rule_revision: looklab_schema::RuleRevision::new(rule)?,
        };
        if matches!(
            engine_prerequisite_applicable(conn, &id).await?,
            Some(AssessmentOutcome::Pass)
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn project_member_claim(global: &ReportScope, realization: &BodyRealizationId) -> ReportScope {
    let points = global
        .points
        .iter()
        .filter(|point| match &point.firmware {
            Some(firmware) => {
                firmware.body == realization.body && firmware.epoch == realization.epoch
            }
            None => {
                global.assessed_bodies.len() == 1
                    && global.assessed_bodies.first() == Some(&realization.body)
            }
        })
        .cloned()
        .collect();
    ReportScope {
        points,
        combination_basis: global.combination_basis,
        defaults_assessed: global.defaults_assessed,
        output_encoding: global.output_encoding,
        colour_cells: global.colour_cells.clone(),
        exposure_cells: global.exposure_cells.clone(),
        assessed_bodies: vec![realization.body.clone()],
        assessed_domain: global.assessed_domain.clone(),
    }
}

fn scope_covers(member: &ReportScope, claim: &ReportScope) -> bool {
    member.output_encoding == claim.output_encoding
        && claim
            .points
            .iter()
            .all(|point| member.points.contains(point))
        && claim
            .colour_cells
            .iter()
            .all(|cell| member.colour_cells.contains(cell))
        && (claim.exposure_cells.is_empty()
            || member.exposure_cells.is_empty()
            || claim
                .exposure_cells
                .iter()
                .all(|cell| member.exposure_cells.contains(cell)))
}

fn mask_covers(mask: &SupportedMask, claim: &ReportScope) -> bool {
    claim.colour_cells.iter().all(|cell| mask.contains(cell))
        && claim.exposure_cells.iter().all(|cell| mask.contains(cell))
}

pub async fn record_cohort_admission(
    conn: &mut SqliteConnection,
    request: &CohortAdmissionRequest,
    now: i64,
) -> Result<()> {
    let mut tx = sqlx::Acquire::begin(conn).await?;
    record_cohort_admission_in(&mut tx, request, now).await?;
    tx.commit().await?;
    Ok(())
}

async fn record_cohort_admission_in(
    conn: &mut SqliteConnection,
    request: &CohortAdmissionRequest,
    now: i64,
) -> Result<()> {
    let recorded: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM model_cohort_admissions
         WHERE family = ? AND target_version = ? AND report_id = ?)",
    )
    .bind(request.family.as_str())
    .bind(i64::from(request.target.version.get()))
    .bind(request.report.to_hex())
    .fetch_one(&mut *conn)
    .await?;
    if recorded {
        return Ok(());
    }
    let stored = report(conn, &request.report)
        .await?
        .ok_or_else(|| StoreError::InvalidInput("unknown cohort admission report".to_owned()))?;
    let subject_matches = matches!(
        &stored.report.subject,
        ModelSubject::SharedFamily { family } if family == &request.family
    );
    let candidate_matches = matches!(
        &stored.report.candidate,
        ModelVersionId::SharedFamily { target } if target == &request.target
    );
    if !subject_matches
        || !candidate_matches
        || stored.report.capability != QualificationCapability::CrossBodyAdmission
        || !matches!(stored.report.outcome, AssessmentOutcome::Pass)
        || stored.report.scope.assessed_domain != request.assessed_domain
        || !report_current(conn, &request.report).await?
        || !engine_prerequisite_passes(conn, &request.report).await?
    {
        return Err(StoreError::InvalidInput(
            "cohort admission requires an applicable cross-body pass, its domain and a passing engine prerequisite"
                .to_owned(),
        ));
    }
    if request.members.is_empty() {
        return Err(StoreError::InvalidInput(
            "cohort admission requires at least one member".to_owned(),
        ));
    }
    let proof_scope = stored.report.scope.clone();
    let mut admitted_members = Vec::new();
    for member in &request.members {
        let CohortMember::Admitted {
            realization,
            report: member_report_id,
            ..
        } = member
        else {
            return Err(StoreError::InvalidInput(
                "cohort admission members must carry an exact proof binding".to_owned(),
            ));
        };
        if realization.target != request.target {
            return Err(StoreError::InvalidInput(
                "an admitted cohort member pins another family target".to_owned(),
            ));
        }
        let Some(member_report) = report(conn, member_report_id).await? else {
            return Err(StoreError::InvalidInput(
                "an admitted cohort member's report is unknown".to_owned(),
            ));
        };
        if member_report.report.candidate
            != (ModelVersionId::BodyRealization {
                realization: realization.clone(),
            })
            || member_report.report.subject.key()
                != SubjectKey::for_realization(&realization.realization)
            || !matches!(member_report.report.outcome, AssessmentOutcome::Pass)
            || !matches!(
                member_report.report.capability,
                QualificationCapability::NativePrediction
                    | QualificationCapability::ControlsMatching
            )
            || !report_current(conn, member_report_id).await?
        {
            return Err(StoreError::InvalidInput(
                "an admitted cohort member needs a passing report for that exact realization and claimed scope"
                    .to_owned(),
            ));
        }
        let claim = project_member_claim(&proof_scope, &realization.realization);
        if claim.points.is_empty()
            || !scope_covers(&member_report.report.scope, &claim)
            || !mask_covers(&member_report.report.supported_mask, &claim)
        {
            return Err(StoreError::InvalidInput(
                "an admitted cohort member's report does not cover the projected proof".to_owned(),
            ));
        }
        let claim_cells: Vec<CellId> = claim
            .colour_cells
            .iter()
            .chain(claim.exposure_cells.iter())
            .cloned()
            .collect();
        let supported_mask = member_report
            .report
            .supported_mask
            .restricted_to(&claim_cells)
            .intersection(&stored.report.supported_mask.restricted_to(&claim_cells));
        if supported_mask.is_empty() {
            return Err(StoreError::InvalidInput(
                "an admitted cohort member has no shared supported cells with the proof".to_owned(),
            ));
        }
        admitted_members.push(CohortMember::Admitted {
            realization: realization.clone(),
            report: *member_report_id,
            scope: Box::new(claim),
            supported_mask,
        });
        insert_dependency_edges_internal(
            conn,
            "report",
            &request.report.to_hex(),
            &[DependencyRef::required(
                DependencyKind::Report,
                DependencyTarget::report(member_report_id),
            )],
            now,
            false,
        )
        .await?;
    }
    let previous = family_cohort(conn, &request.family, CohortRole::Admitted).await?;
    let scope_changed = previous.members.len() != admitted_members.len()
        || admitted_members.iter().any(|candidate| {
            let CohortMember::Admitted {
                realization,
                scope,
                supported_mask,
                ..
            } = candidate
            else {
                return true;
            };
            !previous.members.iter().any(|member| {
                matches!(member,
                CohortMember::Admitted {
                    realization: old, scope: old_scope, supported_mask: old_mask, ..
                } if old.realization == realization.realization && old_scope == scope
                    && old_mask == supported_mask)
            })
        });
    let mut affected = BTreeSet::new();
    if scope_changed {
        for member in previous.members.iter().chain(&admitted_members) {
            if let CohortMember::Admitted { realization, .. } = member {
                affected.insert(realization.realization.clone());
            }
        }
    }
    let digest = cohort_digest(&admitted_members);
    let revision = record_cohort_revision(
        conn,
        &request.family,
        CohortRole::Admitted,
        CohortBasis::CrossBodyAdmission,
        digest,
        &admitted_members,
        now,
    )
    .await?;
    sqlx::query(
        "INSERT INTO model_cohort_admissions
         (family, target_version, report_id, cohort_revision, assessed_domain, recorded_at)
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(request.family.as_str())
    .bind(i64::from(request.target.version.get()))
    .bind(request.report.to_hex())
    .bind(i64::from(revision.get()))
    .bind(request.assessed_domain.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if scope_changed {
        let advanced = calibration::fence_changed_cohort(conn, &request.family, now).await?;
        let mut bodies = BTreeSet::new();
        for realization in affected {
            bodies.insert(realization.body.clone());
            note_evidence_arrival(
                conn,
                &ModelSubject::BodyRealization { realization }.key(),
                now,
            )
            .await?;
        }
        for body in bodies.difference(&advanced) {
            note_calibration_change(conn, body, CalibrationLane::Qualified, now).await?;
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum RealizationWorkPhase {
    Native,
    Recipe,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RealizationWorkGenerations {
    pub native: PendingGeneration,
    pub recipe: PendingGeneration,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FitEvidenceWork {
    FamilyNative(LookId),
    Realization(BodyRealizationId, RealizationWorkPhase),
}

pub(crate) async fn advance_fit_evidence_work(
    conn: &mut SqliteConnection,
    work: FitEvidenceWork,
    now: i64,
) -> Result<()> {
    let key = match work {
        FitEvidenceWork::FamilyNative(family) => SubjectKey::for_family(&family),
        FitEvidenceWork::Realization(realization, RealizationWorkPhase::Native) => {
            SubjectKey::for_realization(&realization)
        }
        FitEvidenceWork::Realization(realization, RealizationWorkPhase::Recipe) => {
            let key = SubjectKey::for_realization(&realization);
            let mut tx = sqlx::Acquire::begin(conn).await?;
            let generation = note_evidence_arrival(&mut tx, &key, now).await?;
            let generation = i64::try_from(generation.get())
                .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
            sqlx::query(
                "INSERT INTO model_realization_work_phases
                 (subject_key, native_generation, recipe_generation) VALUES (?1, ?2 - 1, ?2)
                 ON CONFLICT (subject_key) DO UPDATE SET
                     native_generation = CASE
                         WHEN excluded.native_generation > recipe_generation THEN excluded.native_generation
                         ELSE native_generation END,
                     recipe_generation = excluded.recipe_generation",
            )
            .bind(key.as_str())
            .bind(generation)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(());
        }
    };
    note_evidence_arrival(conn, &key, now).await?;
    Ok(())
}

pub async fn pending_realization_phases(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<Option<RealizationWorkGenerations>> {
    let phases: Option<(i64, i64)> = sqlx::query_as(
        "SELECT CASE WHEN p.generation > w.recipe_generation THEN p.generation
                     ELSE w.native_generation END, w.recipe_generation
         FROM model_realization_work_phases w JOIN model_pending_work p USING (subject_key)
         WHERE w.subject_key = ?",
    )
    .bind(subject.as_str())
    .fetch_optional(conn)
    .await?;
    Ok(phases.map(|(native, recipe)| RealizationWorkGenerations {
        native: PendingGeneration::new(u64::try_from(native).unwrap_or(0)),
        recipe: PendingGeneration::new(u64::try_from(recipe).unwrap_or(0)),
    }))
}

pub(crate) async fn fit_evidence_work(
    conn: &mut SqliteConnection,
    realization: &BodyRealizationId,
    native_family: Option<&LookId>,
) -> Result<FitEvidenceWork> {
    if let Some(family) = native_family {
        let admitted = family_cohort(conn, family, CohortRole::Admitted).await?;
        let admitted_current =
            matches!(admitted.state, FamilyCohortState::Current) && !admitted.members.is_empty();
        let member = if admitted_current {
            admitted.members.iter().any(|member| {
                matches!(member,
                CohortMember::Admitted { realization: version, .. }
                    if version.realization == *realization)
            })
        } else {
            let seed = family_cohort(conn, family, CohortRole::Seed).await?;
            if seed.members.is_empty() {
                family_head(conn, family).await?.is_none()
            } else {
                seed.members.iter().any(
                    |member| matches!(member, CohortMember::Seed { body } if body == &realization.body),
                )
            }
        };
        if member {
            return Ok(FitEvidenceWork::FamilyNative(family.clone()));
        }
    }
    let phase = if native_family.is_some() {
        RealizationWorkPhase::Native
    } else {
        RealizationWorkPhase::Recipe
    };
    Ok(FitEvidenceWork::Realization(realization.clone(), phase))
}

pub async fn note_fit_evidence(
    conn: &mut SqliteConnection,
    realization: &BodyRealizationId,
    native_family: Option<&LookId>,
    now: i64,
) -> Result<()> {
    let work = fit_evidence_work(conn, realization, native_family).await?;
    if matches!(&work, FitEvidenceWork::FamilyNative(_)) {
        register_subject(
            conn,
            &ModelSubject::BodyRealization {
                realization: realization.clone(),
            },
            now,
        )
        .await?;
    }
    advance_fit_evidence_work(conn, work, now).await?;
    crate::model_events::request_refit(conn, now).await?;
    Ok(())
}

async fn insert_eligibility_snapshot(
    conn: &mut SqliteConnection,
    eligibility: &TargetEligibility,
    now: i64,
) -> Result<EligibilitySnapshotId> {
    let eligibility = eligibility.clone().sealed();
    let id = eligibility.id;
    sqlx::query(
        "INSERT INTO model_target_eligibility_snapshots
         (id, target, basis, artifacts, base_pin, support_uncertainty_source, status, reasons,
          recorded_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id.to_hex())
    .bind(eligibility.target.to_key())
    .bind(eligibility.basis.as_str())
    .bind(serde_json::to_string(&eligibility.artifacts)?)
    .bind(serde_json::to_string(&eligibility.base_pin)?)
    .bind(
        eligibility
            .support_uncertainty_source
            .as_ref()
            .map(looklab_schema::SourceRef::as_str),
    )
    .bind(eligibility.status.as_str())
    .bind(serde_json::to_string(&eligibility.reasons)?)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    insert_dependency_edges_internal(
        conn,
        "target_eligibility",
        &id.to_hex(),
        &eligibility.dependencies,
        now,
        true,
    )
    .await?;
    Ok(id)
}

pub async fn record_target_eligibility(
    conn: &mut SqliteConnection,
    eligibility: &TargetEligibility,
    now: i64,
) -> Result<EligibilitySnapshotId> {
    let target_exists: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM look_versions WHERE look = ? AND version = ?")
            .bind(eligibility.target.look.as_str())
            .bind(i64::from(eligibility.target.version.get()))
            .fetch_one(&mut *conn)
            .await?;
    if target_exists == 0 {
        return Err(StoreError::UnknownPublishedTarget(
            eligibility.target.clone(),
        ));
    }
    let previous: Option<String> = sqlx::query_scalar(
        "SELECT snapshot_id FROM model_target_eligibility_current WHERE target = ?",
    )
    .bind(eligibility.target.to_key())
    .fetch_optional(&mut *conn)
    .await?;
    let id = insert_eligibility_snapshot(conn, eligibility, now).await?;
    sqlx::query(
        "INSERT INTO model_target_eligibility_current (target, snapshot_id, updated_at)
         VALUES (?, ?, ?)
         ON CONFLICT (target) DO UPDATE
         SET snapshot_id = excluded.snapshot_id, updated_at = excluded.updated_at",
    )
    .bind(eligibility.target.to_key())
    .bind(id.to_hex())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if previous.as_deref() != Some(id.to_hex().as_str()) {
        bump_publication(conn).await?;
    }
    Ok(id)
}

pub async fn target_eligibility(
    conn: &mut SqliteConnection,
    target: &PublishedTargetId,
) -> Result<Option<TargetEligibility>> {
    let snapshot: Option<String> = sqlx::query_scalar(
        "SELECT snapshot_id FROM model_target_eligibility_current WHERE target = ?",
    )
    .bind(target.to_key())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(snapshot) = snapshot else {
        return Ok(None);
    };
    let id = EligibilitySnapshotId::parse(&snapshot)
        .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
    target_eligibility_snapshot(conn, &id).await
}

pub async fn target_eligibility_snapshot(
    conn: &mut SqliteConnection,
    id: &EligibilitySnapshotId,
) -> Result<Option<TargetEligibility>> {
    let row = sqlx::query(
        "SELECT target, basis, artifacts, base_pin, support_uncertainty_source, status, reasons
         FROM model_target_eligibility_snapshots WHERE id = ?",
    )
    .bind(id.to_hex())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(TargetEligibility {
        id: *id,
        target: PublishedTargetId::parse(&row.try_get::<String, _>("target")?)?,
        basis: TargetBasis::parse(row.try_get::<String, _>("basis")?.as_str())?,
        artifacts: serde_json::from_str(&row.try_get::<String, _>("artifacts")?)?,
        base_pin: serde_json::from_str(
            &row.try_get::<Option<String>, _>("base_pin")?
                .unwrap_or_else(|| "null".to_owned()),
        )?,
        support_uncertainty_source: row
            .try_get::<Option<String>, _>("support_uncertainty_source")?
            .map(looklab_schema::SourceRef::new)
            .transpose()?,
        status: TargetEligibilityStatus::parse(row.try_get::<String, _>("status")?.as_str())?,
        reasons: serde_json::from_str(&row.try_get::<String, _>("reasons")?)?,
        dependencies: dependencies(conn, "target_eligibility", &id.to_hex()).await?,
    }))
}

pub async fn target_eligibilities(conn: &mut SqliteConnection) -> Result<Vec<TargetEligibility>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT snapshot_id FROM model_target_eligibility_current ORDER BY target",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut eligibilities = Vec::new();
    for id in ids {
        let id = EligibilitySnapshotId::parse(&id)
            .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
        if let Some(eligibility) = target_eligibility_snapshot(conn, &id).await? {
            eligibilities.push(eligibility);
        }
    }
    Ok(eligibilities)
}

pub async fn note_evidence_arrival(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    now: i64,
) -> Result<PendingGeneration> {
    let parsed = parse_subject(subject.as_str())?;
    register_subject(conn, &parsed, now).await?;
    let generation: i64 = sqlx::query_scalar(
        "INSERT INTO model_pending_work (subject_key, generation, updated_at)
         VALUES (?, 1, ?)
         ON CONFLICT (subject_key) DO UPDATE
         SET generation = model_pending_work.generation + 1,
             updated_at = excluded.updated_at
         RETURNING generation",
    )
    .bind(subject.as_str())
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    Ok(PendingGeneration::new(
        u64::try_from(generation).unwrap_or(0),
    ))
}

pub async fn pending_generation(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<PendingGeneration> {
    let generation: Option<i64> =
        sqlx::query_scalar("SELECT generation FROM model_pending_work WHERE subject_key = ?")
            .bind(subject.as_str())
            .fetch_optional(&mut *conn)
            .await?;
    Ok(PendingGeneration::new(
        generation
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or(0),
    ))
}

pub async fn current_projection(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    use_: ProjectionUse,
    capability: QualificationCapability,
    scope_key: &ScopeKey,
) -> Result<Option<looklab_schema::CurrentProjection>> {
    let row = sqlx::query(
        "SELECT subject_key, \"use\", capability, scope_key, selected_report_id,
                selected_candidate_kind, selected_candidate_id, selected_candidate_target,
                selected_candidate_version, pending_generation, applicability,
                invalidated_reason
         FROM model_effective_projections
         WHERE subject_key = ? AND \"use\" = ? AND capability = ? AND scope_key = ?",
    )
    .bind(subject.as_str())
    .bind(use_.as_str())
    .bind(capability.as_str())
    .bind(scope_key.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| projection_from_row(&row)).transpose()
}

pub async fn current_projections(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    use_: ProjectionUse,
) -> Result<Vec<looklab_schema::CurrentProjection>> {
    let rows = sqlx::query(
        "SELECT subject_key, \"use\", capability, scope_key, selected_report_id,
                selected_candidate_kind, selected_candidate_id, selected_candidate_target,
                selected_candidate_version, pending_generation, applicability,
                invalidated_reason
         FROM model_effective_projections
         WHERE subject_key = ? AND \"use\" = ?
         ORDER BY capability, scope_key",
    )
    .bind(subject.as_str())
    .bind(use_.as_str())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(projection_from_row).collect()
}

pub async fn applicability(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    use_: ProjectionUse,
    capability: QualificationCapability,
    scope_key: &ScopeKey,
) -> Result<Applicability> {
    Ok(
        current_projection(conn, subject, use_, capability, scope_key)
            .await?
            .map_or(Applicability::Unassessed, |projection| {
                projection.applicability
            }),
    )
}

fn projection_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<looklab_schema::CurrentProjection> {
    let subject_key: String = row.try_get("subject_key")?;
    let selected_report: Option<String> = row.try_get("selected_report_id")?;
    let candidate_kind: Option<String> = row.try_get("selected_candidate_kind")?;
    let candidate_id: Option<String> = row.try_get("selected_candidate_id")?;
    let candidate_target: Option<String> = row.try_get("selected_candidate_target")?;
    let candidate_version: Option<i64> = row.try_get("selected_candidate_version")?;
    let selected_candidate = match (
        candidate_kind,
        candidate_id,
        candidate_target,
        candidate_version,
    ) {
        (Some(kind), Some(id), Some(target), Some(version)) => Some(candidate_from_columns(
            &kind,
            &id,
            &target,
            version,
            &subject_key,
        )?),
        _ => None,
    };
    let pending: i64 = row.try_get("pending_generation")?;
    let applicability = projection_applicability(row)?;
    Ok(looklab_schema::CurrentProjection {
        subject: SubjectKey::new(subject_key)?,
        use_: ProjectionUse::parse(row.try_get::<String, _>("use")?.as_str())?,
        capability: QualificationCapability::parse(
            row.try_get::<String, _>("capability")?.as_str(),
        )?,
        scope_key: ScopeKey::parse(&row.try_get::<String, _>("scope_key")?)?,
        selected_report: selected_report.map(|value| report_id(&value)).transpose()?,
        selected_candidate,
        pending_generation: PendingGeneration::new(u64::try_from(pending).unwrap_or(0)),
        applicability,
    })
}

fn projection_applicability(row: &sqlx::sqlite::SqliteRow) -> Result<Applicability> {
    parse_applicability(
        row.try_get::<&str, _>("applicability")?,
        row.try_get::<Option<&str>, _>("invalidated_reason")?,
    )
}

fn parse_applicability(text: &str, reason: Option<&str>) -> Result<Applicability> {
    match text {
        "current" => Ok(Applicability::Current),
        "invalidated" => Ok(Applicability::Invalidated {
            reason: InvalidationReason::parse(reason.unwrap_or_default())?,
        }),
        "unassessed" => Ok(Applicability::Unassessed),
        other => Err(StoreError::InvalidInput(format!(
            "unknown applicability `{other}`"
        ))),
    }
}

pub async fn qualified_selection(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    capability: QualificationCapability,
    scope_key: &ScopeKey,
) -> Result<Option<QualifiedSelection>> {
    let Some(projection) = current_projection(
        conn,
        subject,
        ProjectionUse::QualifiedMatch,
        capability,
        scope_key,
    )
    .await?
    else {
        return Ok(None);
    };
    if !projection.applicability.is_current() {
        return Ok(None);
    }
    let Some(report_id) = projection.selected_report else {
        return Ok(None);
    };
    let Some(candidate) = projection.selected_candidate.as_ref() else {
        return Ok(None);
    };
    let Some(stored) = report(conn, &report_id).await? else {
        return Ok(None);
    };
    if stored.report.candidate != *candidate
        || !matches!(stored.report.outcome, AssessmentOutcome::Pass)
        || stored.report.capability != capability
        || (capability == QualificationCapability::ControlsMatching
            && !stored
                .report
                .provenance
                .rule_revision
                .supports_unaided_controls_matching())
        || stored.report.scope.key() != *scope_key
        || !report_applicable(conn, &report_id).await?
    {
        return Ok(None);
    }
    let target = match candidate {
        ModelVersionId::SharedFamily { target } => target,
        ModelVersionId::BodyRealization { realization } => &realization.target,
    };
    if !target_published(conn, target).await?
        || !target_currently_eligible(conn, target).await?
        || !target_applicable(conn, target).await?
    {
        return Ok(None);
    }
    Ok(Some(QualifiedSelection {
        projection,
        report: stored.report,
    }))
}

async fn lease_valid(conn: &mut SqliteConnection, lease: JobLease<'_>) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM jobs WHERE id = ? AND attempts = ? AND status = 'running'",
    )
    .bind(lease.job.as_str())
    .bind(lease.attempts)
    .fetch_one(&mut *conn)
    .await?;
    Ok(count == 1)
}

/// The target has a version manifest under a lifecycle status new selections may use.
async fn target_published(conn: &mut SqliteConnection, target: &FamilyTargetId) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM version_manifests m
         JOIN look_versions v ON v.id = m.look_version_id
         WHERE v.look = ? AND v.version = ?
           AND v.status IN ('provisional', 'rooted', 'published')",
    )
    .bind(target.family.as_str())
    .bind(i64::from(target.version.get()))
    .fetch_one(&mut *conn)
    .await?;
    Ok(count > 0)
}

/// The target's publication-eligibility snapshot is current and eligible.
async fn target_currently_eligible(
    conn: &mut SqliteConnection,
    target: &FamilyTargetId,
) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_target_eligibility_current c
         JOIN model_target_eligibility_snapshots s ON s.id = c.snapshot_id
         WHERE c.target = ? AND s.target = c.target AND s.status = 'eligible'",
    )
    .bind(target.to_key())
    .fetch_one(&mut *conn)
    .await?;
    Ok(count > 0)
}

/// The exact target version was revoked as a family version.
async fn target_revoked(conn: &mut SqliteConnection, target: &FamilyTargetId) -> Result<bool> {
    let revoked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_revoked_dependencies
         WHERE kind = 'family_version' AND target = ?",
    )
    .bind(target.to_key())
    .fetch_one(&mut *conn)
    .await?;
    Ok(revoked > 0)
}

/// The exact target version is not revoked and, when it is the family head, remains applicable.
async fn target_applicable(conn: &mut SqliteConnection, target: &FamilyTargetId) -> Result<bool> {
    if target_revoked(conn, target).await? {
        return Ok(false);
    }
    let head: Option<String> = sqlx::query_scalar(
        "SELECT applicability FROM model_family_heads
         WHERE family = ? AND head_version = ?",
    )
    .bind(target.family.as_str())
    .bind(i64::from(target.version.get()))
    .fetch_optional(&mut *conn)
    .await?;
    Ok(head.as_deref() != Some("invalidated"))
}

async fn family_target_exists(
    conn: &mut SqliteConnection,
    target: &FamilyTargetId,
) -> Result<bool> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM look_versions WHERE look = ? AND version = ?")
            .bind(target.family.as_str())
            .bind(i64::from(target.version.get()))
            .fetch_one(&mut *conn)
            .await?;
    Ok(count > 0)
}

struct RevisionRow {
    subject_key: SubjectKey,
    body: BodyId,
    version: RealizationVersion,
    estimator: RealizationEstimator,
    target: FamilyTargetId,
    body_calibration: Option<CalibrationVersionId>,
    status: RealizationStatus,
    safety: CandidateSafety,
}

async fn revision_row(
    conn: &mut SqliteConnection,
    id: &RealizationRevisionId,
) -> Result<Option<RevisionRow>> {
    let row = sqlx::query(
        "SELECT r.subject_key, r.body, r.version, r.family, r.target_version, r.status,
                r.numerical, r.release_gates, r.estimator, b.calibration_id
         FROM model_realization_revisions r
         LEFT JOIN model_calibration_body_states b ON b.body = r.body AND b.body_state_version = r.body_state_version
         WHERE r.id = ?",
    )
    .bind(id.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        Ok(RevisionRow {
            subject_key: SubjectKey::new(row.try_get::<&str, _>("subject_key")?)?,
            body: body_id(row.try_get("body")?)?,
            version: RealizationVersion::new(
                u32::try_from(row.try_get::<i64, _>("version")?).unwrap_or(0),
            )
            .ok_or_else(|| StoreError::InvalidInput("invalid realization version".to_owned()))?,
            estimator: RealizationEstimator::parse(row.try_get::<&str, _>("estimator")?)?,
            body_calibration: row
                .try_get::<Option<&str>, _>("calibration_id")?
                .map(parse_calibration_id)
                .transpose()?,
            target: FamilyTargetId {
                family: look_id(&row.try_get::<String, _>("family")?)?,
                version: TargetVersion::new(
                    u32::try_from(row.try_get::<i64, _>("target_version")?).unwrap_or(0),
                )
                .ok_or_else(|| StoreError::InvalidInput("invalid target version".to_owned()))?,
            },
            status: RealizationStatus::parse(row.try_get::<String, _>("status")?.as_str())?,
            safety: CandidateSafety {
                numerical: SafetyCheck::parse(row.try_get::<String, _>("numerical")?.as_str())?,
                release_gates: SafetyCheck::parse(
                    row.try_get::<String, _>("release_gates")?.as_str(),
                )?,
            },
        })
    })
    .transpose()
}

fn selection_matches(
    projection: Option<&looklab_schema::CurrentProjection>,
    expected: ExpectedSelection<'_>,
) -> bool {
    match expected {
        ExpectedSelection::Absent => projection.is_none_or(|projection| {
            projection.selected_candidate.is_none() && projection.selected_report.is_none()
        }),
        ExpectedSelection::Selected(selection) => projection.is_some_and(|projection| {
            projection.selected_report == selection.report.copied()
                && projection
                    .selected_candidate
                    .as_ref()
                    .map(ModelVersionId::candidate_id)
                    == Some(selection.revision.to_string())
        }),
    }
}

async fn check_supersession(
    conn: &mut SqliteConnection,
    request: &RealizationSelection<'_>,
    destination: Option<&ModelReport>,
) -> Result<Option<SelectionRejection>> {
    for expectation in request.supersedes {
        let projection = current_projection(
            conn,
            request.subject,
            request.use_,
            request.capability,
            expectation.scope_key,
        )
        .await?;
        if !selection_matches(projection.as_ref(), expectation.expected) {
            return Ok(Some(SelectionRejection::SupersessionStale(
                expectation.scope_key.clone(),
            )));
        }
        if let ExpectedSelection::Selected(selection) = expectation.expected {
            let Some(destination) = destination else {
                return Ok(Some(SelectionRejection::SupersessionRequiresReport));
            };
            let Some(report_id) = selection.report else {
                return Ok(Some(SelectionRejection::SupersessionStale(
                    expectation.scope_key.clone(),
                )));
            };
            let Some(stored) = report(conn, report_id).await? else {
                return Ok(Some(SelectionRejection::SupersessionStale(
                    expectation.scope_key.clone(),
                )));
            };
            if !destination.scope.overlaps(&stored.report.scope)
                || !destination
                    .supported_mask
                    .overlaps(&stored.report.supported_mask)
            {
                return Ok(Some(SelectionRejection::DisjointSupersession(
                    expectation.scope_key.clone(),
                )));
            }
        }
    }
    Ok(None)
}

pub async fn select_realization(
    conn: &mut SqliteConnection,
    request: &RealizationSelection<'_>,
    now: i64,
) -> Result<SelectionOutcome> {
    if !lease_valid(conn, request.lease).await? {
        return Ok(SelectionOutcome::Rejected(SelectionRejection::LeaseLost));
    }
    if !sources_current(conn, request.sources).await? {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::SupersededSources,
        ));
    }
    if !anchor_matches(
        conn,
        &SubjectKey::for_family(&request.target.family),
        request.expected_anchor,
    )
    .await?
    {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::AnchorChanged,
        ));
    }
    let Some(revision) = revision_row(conn, request.revision).await? else {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::UnknownRevision(request.revision.clone()),
        ));
    };
    if revision_invalidated(conn, request.revision).await? {
        return Ok(SelectionOutcome::Rejected(SelectionRejection::Invalidated(
            request.revision.clone(),
        )));
    }
    if revision.subject_key != *request.subject {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::WrongSubject {
                expected: request.subject.clone(),
                actual: revision.subject_key,
            },
        ));
    }
    if revision.target != *request.target {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::TargetMismatch {
                pinned: revision.target,
                requested: request.target.clone(),
            },
        ));
    }
    if revision.status != RealizationStatus::Candidate {
        return Ok(SelectionOutcome::Rejected(SelectionRejection::NotAccepted(
            revision.status,
        )));
    }
    if !revision.safety.accepted() {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::SafetyFailed(revision.safety),
        ));
    }
    if revision.estimator == RealizationEstimator::Diagnostic
        || realization_estimator_superseded(conn, request.revision).await?
    {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::SupersededEstimator,
        ));
    }
    if !target_published(conn, request.target).await? {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::TargetUnpublished(request.target.clone()),
        ));
    }
    if !target_currently_eligible(conn, request.target).await? {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::TargetIneligible(request.target.clone()),
        ));
    }
    if !target_applicable(conn, request.target).await? {
        return Ok(SelectionOutcome::Rejected(
            SelectionRejection::TargetInvalidated(request.target.clone()),
        ));
    }
    let target_pin = family_calibration_pin(conn, request.target).await?;
    let calibration_pins = [
        target_pin,
        revision
            .body_calibration
            .filter(|pin| Some(*pin) != target_pin),
    ];
    for pin in calibration_pins.into_iter().flatten() {
        if !calibration_allows_new_selection(conn, pin, request.use_).await? {
            return Ok(SelectionOutcome::Rejected(
                SelectionRejection::TargetIneligible(request.target.clone()),
            ));
        }
    }
    let selected_report = match request.use_ {
        ProjectionUse::QualifiedMatch => {
            let Some(report_id) = request.report else {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::MissingReport,
                ));
            };
            let Some(header) = report_header(conn, report_id).await? else {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::UnknownReport(*report_id),
                ));
            };
            if header.subject_key != request.subject.as_str() {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::ReportSubjectMismatch(*report_id),
                ));
            }
            if header.candidate_kind != ModelVersionKind::BodyRealization.as_str()
                || header.candidate_id != request.revision.as_str()
                || header.candidate_target != request.target.to_key()
                || Some(header.candidate_version)
                    != request
                        .revision
                        .as_str()
                        .rsplit_once('@')
                        .and_then(|(_, version)| version.parse::<u32>().ok())
                        .map(i64::from)
            {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::ReportCandidateMismatch(*report_id),
                ));
            }
            if header.capability != request.capability {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::CapabilityMismatch {
                        required: request.capability,
                        actual: header.capability,
                    },
                ));
            }
            if header.scope_key != request.scope_key.as_str() {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::ReportScopeMismatch(*report_id),
                ));
            }
            if !matches!(header.outcome, AssessmentOutcome::Pass) {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::OutcomeNotPass(header.outcome),
                ));
            }
            if !report_current(conn, report_id).await? {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::ReportInapplicable(*report_id),
                ));
            }
            if let Some(rejection) =
                verify_owner_snapshot(conn, "report", &report_id.to_hex(), request.snapshot).await?
            {
                return Ok(SelectionOutcome::Rejected(rejection));
            }
            if !report_independent_of_calibration(
                conn,
                &revision.body,
                report_id,
                calibration_pins.into_iter().flatten(),
            )
            .await?
            {
                return Ok(SelectionOutcome::Rejected(
                    SelectionRejection::CalibrationHoldoutNotIndependent(*report_id),
                ));
            }
            Some(*report_id)
        }
        ProjectionUse::ExperimentalMatch | ProjectionUse::Preview => None,
    };
    let destination_report = if let Some(report_id) = request.report {
        report(conn, report_id).await?.map(|stored| stored.report)
    } else {
        None
    };
    if let Some(rejection) = check_supersession(conn, request, destination_report.as_ref()).await? {
        return Ok(SelectionOutcome::Rejected(rejection));
    }
    if let Some(rejection) = verify_owner_snapshot(
        conn,
        "realization_revision",
        request.revision.as_str(),
        request.snapshot,
    )
    .await?
    {
        return Ok(SelectionOutcome::Rejected(rejection));
    }
    sqlx::query(
        "INSERT INTO model_current_projections
         (subject_key, \"use\", capability, scope_key, pending_generation, applicability,
          updated_at)
         VALUES (?, ?, ?, ?, 0, 'current', ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(request.subject.as_str())
    .bind(request.use_.as_str())
    .bind(request.capability.as_str())
    .bind(request.scope_key.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let (expected_kind, expected_id, expected_report) = match request.expected {
        ExpectedSelection::Absent => (None, None, None),
        ExpectedSelection::Selected(selection) => (
            Some(ModelVersionKind::BodyRealization.as_str()),
            Some(selection.revision.as_str()),
            selection.report.copied().map(ModelReportId::to_hex),
        ),
    };
    let updated = sqlx::query(
        "UPDATE model_current_projections
         SET selected_report_id = ?, selected_candidate_kind = 'body_realization',
             selected_candidate_id = ?, selected_candidate_target = ?,
             selected_candidate_version = ?, pending_generation = ?, applicability = 'current',
             invalidated_reason = NULL, updated_at = ?
         WHERE subject_key = ? AND \"use\" = ? AND capability = ? AND scope_key = ?
           AND selected_candidate_kind IS ? AND selected_candidate_id IS ?
           AND selected_report_id IS ?
           AND NOT EXISTS (SELECT 1 FROM model_superseded_realization_estimators WHERE id = ?)
           AND NOT (applicability = 'current' AND COALESCE(selected_candidate_target = ?, 0)
               AND selected_candidate_version > ?
               AND EXISTS (SELECT 1 FROM model_realization_revisions
                           WHERE id = selected_candidate_id AND estimator = ?))",
    )
    .bind(selected_report.map(ModelReportId::to_hex))
    .bind(request.revision.as_str())
    .bind(request.target.to_key())
    .bind(i64::from(revision.version.get()))
    .bind(i64::try_from(request.observed_pending.get()).unwrap_or(i64::MAX))
    .bind(now)
    .bind(request.subject.as_str())
    .bind(request.use_.as_str())
    .bind(request.capability.as_str())
    .bind(request.scope_key.as_str())
    .bind(expected_kind)
    .bind(expected_id)
    .bind(expected_report)
    .bind(request.revision.as_str())
    .bind(request.target.to_key())
    .bind(i64::from(revision.version.get()))
    .bind(revision.estimator.as_str())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated == 0 {
        let actual: Option<(Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT selected_candidate_id, selected_report_id FROM model_current_projections
             WHERE subject_key = ? AND \"use\" = ? AND capability = ? AND scope_key = ?",
        )
        .bind(request.subject.as_str())
        .bind(request.use_.as_str())
        .bind(request.capability.as_str())
        .bind(request.scope_key.as_str())
        .fetch_optional(&mut *conn)
        .await?;
        let actual = match actual {
            Some((Some(revision), report)) => Some(SelectionRefOwned {
                revision: RealizationRevisionId::new(revision)?,
                report: report.map(|value| report_id(&value)).transpose()?,
            }),
            _ => None,
        };
        return Ok(SelectionOutcome::Stale { actual });
    }
    for expectation in request.supersedes {
        sqlx::query(
            "UPDATE model_current_projections
             SET applicability = 'invalidated', invalidated_reason = 'superseded', updated_at = ?
             WHERE subject_key = ? AND \"use\" = ? AND capability = ? AND scope_key = ?
               AND applicability = 'current'",
        )
        .bind(now)
        .bind(request.subject.as_str())
        .bind(request.use_.as_str())
        .bind(request.capability.as_str())
        .bind(expectation.scope_key.as_str())
        .execute(&mut *conn)
        .await?;
    }
    bump_publication(conn).await?;
    Ok(SelectionOutcome::Selected)
}

pub async fn select_family(
    conn: &mut SqliteConnection,
    request: &FamilySelection<'_>,
    now: i64,
) -> Result<FamilyProjectionOutcome> {
    if !lease_valid(conn, request.lease).await? {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::LeaseLost,
        ));
    }
    if !sources_current(conn, request.sources).await? {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::SupersededSources,
        ));
    }
    if request.target.family != *request.family {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::FamilyTargetMismatch {
                expected: request.family.clone(),
                target: request.target.clone(),
            },
        ));
    }
    if !anchor_matches(
        conn,
        &SubjectKey::for_family(request.family),
        request.expected_anchor,
    )
    .await?
    {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::AnchorChanged,
        ));
    }
    if !target_published(conn, request.target).await? {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::TargetUnpublished(request.target.clone()),
        ));
    }
    if !target_currently_eligible(conn, request.target).await? {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::TargetIneligible(request.target.clone()),
        ));
    }
    if target_revoked(conn, request.target).await? {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::TargetInvalidated(request.target.clone()),
        ));
    }
    if let Some(pin) = family_calibration_pin(conn, request.target).await?
        && (!calibration_allows_new_selection(conn, pin, ProjectionUse::QualifiedMatch).await?
            || calibration_lane(conn, pin).await? != Some(CalibrationLane::Qualified))
    {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::TargetIneligible(request.target.clone()),
        ));
    }
    let Some(head) = family_head(conn, request.family).await? else {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::FamilyHeadInapplicable(request.family.clone()),
        ));
    };
    if head.target != *request.target {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::FamilyHeadMismatch {
                expected: request.target.clone(),
                actual: Some(head.target),
            },
        ));
    }
    let Some(header) = report_header(conn, request.report).await? else {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::UnknownReport(*request.report),
        ));
    };
    if header.subject_key != SubjectKey::for_family(request.family).as_str() {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::ReportSubjectMismatch(*request.report),
        ));
    }
    if header.candidate_kind != ModelVersionKind::SharedFamily.as_str()
        || header.candidate_id != request.target.to_key()
        || header.candidate_target != request.target.to_key()
        || header.candidate_version != i64::from(request.target.version.get())
    {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::ReportCandidateMismatch(*request.report),
        ));
    }
    if header.capability != QualificationCapability::CrossBodyAdmission {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::CapabilityMismatch {
                required: QualificationCapability::CrossBodyAdmission,
                actual: header.capability,
            },
        ));
    }
    if header.scope_key != request.scope_key.as_str() {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::ReportScopeMismatch(*request.report),
        ));
    }
    if !matches!(header.outcome, AssessmentOutcome::Pass) {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::OutcomeNotPass(header.outcome),
        ));
    }
    if !report_current(conn, request.report).await? {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::ReportInapplicable(*request.report),
        ));
    }
    if !engine_prerequisite_passes(conn, request.report).await? {
        return Ok(FamilyProjectionOutcome::Rejected(
            SelectionRejection::EnginePrerequisiteFailed(*request.report),
        ));
    }
    if let Some(rejection) =
        verify_owner_snapshot(conn, "report", &request.report.to_hex(), request.snapshot).await?
    {
        return Ok(FamilyProjectionOutcome::Rejected(rejection));
    }
    let subject = SubjectKey::for_family(request.family);
    sqlx::query(
        "INSERT INTO model_current_projections
         (subject_key, \"use\", capability, scope_key, pending_generation, applicability,
          updated_at)
         VALUES (?, 'qualified_match', 'cross_body_admission', ?, 0, 'current', ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(subject.as_str())
    .bind(request.scope_key.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    let (expected_kind, expected_id, expected_report) = match request.expected {
        ExpectedFamilySelection::Absent => (None, None, None),
        ExpectedFamilySelection::Selected(selection) => (
            Some(ModelVersionKind::SharedFamily.as_str()),
            Some(selection.target.to_key()),
            selection.report.copied().map(ModelReportId::to_hex),
        ),
    };
    let updated = sqlx::query(
        "UPDATE model_current_projections
         SET selected_report_id = ?, selected_candidate_kind = 'shared_family',
             selected_candidate_id = ?, selected_candidate_target = ?,
             selected_candidate_version = ?, pending_generation = ?, applicability = 'current',
             invalidated_reason = NULL, updated_at = ?
         WHERE subject_key = ? AND \"use\" = 'qualified_match'
           AND capability = 'cross_body_admission' AND scope_key = ?
           AND pending_generation <= ?
           AND selected_candidate_kind IS ? AND selected_candidate_id IS ?
           AND selected_report_id IS ?",
    )
    .bind(request.report.to_hex())
    .bind(request.target.to_key())
    .bind(request.target.to_key())
    .bind(i64::from(request.target.version.get()))
    .bind(i64::try_from(request.observed_pending.get()).unwrap_or(i64::MAX))
    .bind(now)
    .bind(subject.as_str())
    .bind(request.scope_key.as_str())
    .bind(i64::try_from(request.observed_pending.get()).unwrap_or(i64::MAX))
    .bind(expected_kind)
    .bind(expected_id)
    .bind(expected_report)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated == 0 {
        let row: Option<(Option<String>, Option<String>, i64)> = sqlx::query_as(
            "SELECT selected_candidate_id, selected_report_id, pending_generation
             FROM model_current_projections
             WHERE subject_key = ? AND \"use\" = 'qualified_match'
               AND capability = 'cross_body_admission' AND scope_key = ?",
        )
        .bind(subject.as_str())
        .bind(request.scope_key.as_str())
        .fetch_optional(&mut *conn)
        .await?;
        let stored = row
            .as_ref()
            .and_then(|(_, _, stored)| u64::try_from(*stored).ok())
            .unwrap_or(0);
        let actual = match row {
            Some((Some(target), report, _)) => Some(FamilySelectionRefOwned {
                target: FamilyTargetId::parse(&target)?,
                report: report.map(|value| report_id(&value)).transpose()?,
            }),
            _ => None,
        };
        let matches_expected = match (request.expected, actual.as_ref()) {
            (ExpectedFamilySelection::Absent, None) => true,
            (ExpectedFamilySelection::Selected(expected), Some(actual)) => {
                actual.target == *expected.target && actual.report.as_ref() == expected.report
            }
            _ => false,
        };
        if matches_expected && stored > request.observed_pending.get() {
            return Ok(FamilyProjectionOutcome::Rejected(
                SelectionRejection::PendingRegressed {
                    selected: PendingGeneration::new(stored),
                    observed: request.observed_pending,
                },
            ));
        }
        return Ok(FamilyProjectionOutcome::Stale { actual });
    }
    sqlx::query(
        "UPDATE model_family_heads
         SET report_id = ?, applicability = 'current', invalidated_reason = NULL,
             assessed_generation = ?, updated_at = ?
         WHERE family = ? AND head_version = ?
           AND (assessed_generation < ?
                OR (assessed_generation = ?
                    AND COALESCE((SELECT created_at FROM model_reports
                                  WHERE id = model_family_heads.report_id), 0)
                        <= (SELECT created_at FROM model_reports WHERE id = ?)))",
    )
    .bind(request.report.to_hex())
    .bind(i64::try_from(request.observed_pending.get()).unwrap_or(i64::MAX))
    .bind(now)
    .bind(request.family.as_str())
    .bind(i64::from(request.target.version.get()))
    .bind(i64::try_from(request.observed_pending.get()).unwrap_or(i64::MAX))
    .bind(i64::try_from(request.observed_pending.get()).unwrap_or(i64::MAX))
    .bind(request.report.to_hex())
    .execute(&mut *conn)
    .await?;
    bump_publication(conn).await?;
    Ok(FamilyProjectionOutcome::Selected)
}

pub async fn seed_family_target(
    conn: &mut SqliteConnection,
    seed: &FamilySeed<'_>,
    now: i64,
) -> Result<FamilySelectionOutcome> {
    if !lease_valid(conn, seed.lease).await? {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::LeaseLost,
        ));
    }
    if !sources_current(conn, seed.sources).await? {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::SupersededSources,
        ));
    }
    if !anchor_matches(
        conn,
        &SubjectKey::for_family(seed.family),
        seed.expected_anchor,
    )
    .await?
    {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::AnchorChanged,
        ));
    }
    if seed.target.family != *seed.family {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::FamilyTargetMismatch {
                expected: seed.family.clone(),
                target: seed.target.clone(),
            },
        ));
    }
    if !seed.safety.accepted() {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::SafetyFailed(seed.safety),
        ));
    }
    if !family_target_exists(conn, seed.target).await? {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::UnknownFamilyTarget(seed.target.clone()),
        ));
    }
    if let Some(rejection) =
        verify_dependency_snapshot(conn, seed.dependencies, seed.snapshot).await?
    {
        return Ok(FamilySelectionOutcome::Rejected(rejection));
    }
    register_subject(
        conn,
        &ModelSubject::SharedFamily {
            family: seed.family.clone(),
        },
        now,
    )
    .await?;
    let inserted = sqlx::query(
        "INSERT INTO model_family_heads
         (family, head_version, source_limited, numerical, release_gates, report_id,
          assessed_generation, applicability, invalidated_reason, updated_at)
         VALUES (?, ?, ?, ?, ?, NULL, ?, 'current', NULL, ?)
         ON CONFLICT (family) DO NOTHING",
    )
    .bind(seed.family.as_str())
    .bind(i64::from(seed.target.version.get()))
    .bind(if seed.source_limited { 1 } else { 0 })
    .bind(seed.safety.numerical.as_str())
    .bind(seed.safety.release_gates.as_str())
    .bind(i64::try_from(seed.observed_pending.get()).unwrap_or(i64::MAX))
    .bind(now)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted == 0 {
        let actual: Option<i64> =
            sqlx::query_scalar("SELECT head_version FROM model_family_heads WHERE family = ?")
                .bind(seed.family.as_str())
                .fetch_optional(&mut *conn)
                .await?;
        return Ok(FamilySelectionOutcome::Stale {
            actual: actual
                .and_then(|value| u32::try_from(value).ok())
                .and_then(TargetVersion::new),
        });
    }
    let owner = seed.target.to_key();
    insert_dependency_edges(conn, "family_head", &owner, seed.dependencies, now).await?;
    record_subject_revision(
        conn,
        &SubjectKey::for_family(seed.family),
        seed.target.version.get(),
        SubjectRevisionRole::Target,
        None,
        None,
        now,
    )
    .await?;
    let seed_members: Vec<CohortMember> = seed
        .seed_bodies
        .iter()
        .map(|body| CohortMember::Seed { body: body.clone() })
        .collect();
    let digest = cohort_digest(&seed_members);
    record_cohort_revision(
        conn,
        seed.family,
        CohortRole::Seed,
        CohortBasis::SeedEvidence,
        digest,
        &seed_members,
        now,
    )
    .await?;
    bump_publication(conn).await?;
    release_reserved_version(conn, &SubjectKey::for_family(seed.family)).await?;
    Ok(FamilySelectionOutcome::Selected)
}

pub async fn advance_family_head(
    conn: &mut SqliteConnection,
    advance: &FamilyAdvance<'_>,
    now: i64,
) -> Result<FamilySelectionOutcome> {
    if !lease_valid(conn, advance.lease).await? {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::LeaseLost,
        ));
    }
    if !sources_current(conn, advance.sources).await? {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::SupersededSources,
        ));
    }
    if !anchor_matches(
        conn,
        &SubjectKey::for_family(advance.family),
        advance.expected_anchor,
    )
    .await?
    {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::AnchorChanged,
        ));
    }
    if advance.target.family != *advance.family {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::FamilyTargetMismatch {
                expected: advance.family.clone(),
                target: advance.target.clone(),
            },
        ));
    }
    if !advance.safety.accepted() {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::SafetyFailed(advance.safety),
        ));
    }
    if !family_target_exists(conn, advance.target).await? {
        return Ok(FamilySelectionOutcome::Rejected(
            SelectionRejection::UnknownFamilyTarget(advance.target.clone()),
        ));
    }
    if let Some(report_id) = advance.report {
        let Some(header) = report_header(conn, report_id).await? else {
            return Ok(FamilySelectionOutcome::Rejected(
                SelectionRejection::UnknownReport(*report_id),
            ));
        };
        if header.subject_key != SubjectKey::for_family(advance.family).as_str() {
            return Ok(FamilySelectionOutcome::Rejected(
                SelectionRejection::ReportSubjectMismatch(*report_id),
            ));
        }
        if header.candidate_kind != ModelVersionKind::SharedFamily.as_str()
            || header.candidate_target != advance.target.to_key()
        {
            return Ok(FamilySelectionOutcome::Rejected(
                SelectionRejection::ReportCandidateMismatch(*report_id),
            ));
        }
        if !matches!(header.outcome, AssessmentOutcome::Pass) {
            return Ok(FamilySelectionOutcome::Rejected(
                SelectionRejection::OutcomeNotPass(header.outcome),
            ));
        }
        if !report_current(conn, report_id).await? {
            return Ok(FamilySelectionOutcome::Rejected(
                SelectionRejection::ReportInapplicable(*report_id),
            ));
        }
        if let Some(rejection) =
            verify_owner_snapshot(conn, "report", &report_id.to_hex(), advance.snapshot).await?
        {
            return Ok(FamilySelectionOutcome::Rejected(rejection));
        }
    }
    if let Some(rejection) =
        verify_dependency_snapshot(conn, advance.dependencies, advance.snapshot).await?
    {
        return Ok(FamilySelectionOutcome::Rejected(rejection));
    }
    let updated = sqlx::query(
        "UPDATE model_family_heads
         SET head_version = ?, source_limited = ?, numerical = ?, release_gates = ?,
             report_id = ?, assessed_generation = ?, applicability = 'current',
             invalidated_reason = NULL, updated_at = ?
         WHERE family = ? AND head_version = ?",
    )
    .bind(i64::from(advance.target.version.get()))
    .bind(if advance.source_limited { 1 } else { 0 })
    .bind(advance.safety.numerical.as_str())
    .bind(advance.safety.release_gates.as_str())
    .bind(advance.report.copied().map(ModelReportId::to_hex))
    .bind(i64::try_from(advance.observed_pending.get()).unwrap_or(i64::MAX))
    .bind(now)
    .bind(advance.family.as_str())
    .bind(i64::from(advance.expected.get()))
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated == 0 {
        let actual: Option<i64> =
            sqlx::query_scalar("SELECT head_version FROM model_family_heads WHERE family = ?")
                .bind(advance.family.as_str())
                .fetch_optional(&mut *conn)
                .await?;
        return Ok(FamilySelectionOutcome::Stale {
            actual: actual
                .and_then(|value| u32::try_from(value).ok())
                .and_then(TargetVersion::new),
        });
    }
    let owner = advance.target.to_key();
    insert_dependency_edges(conn, "family_head", &owner, advance.dependencies, now).await?;
    record_subject_revision(
        conn,
        &SubjectKey::for_family(advance.family),
        advance.target.version.get(),
        SubjectRevisionRole::Target,
        None,
        None,
        now,
    )
    .await?;
    bump_publication(conn).await?;
    release_reserved_version(conn, &SubjectKey::for_family(advance.family)).await?;
    Ok(FamilySelectionOutcome::Selected)
}

pub async fn advance_family_head_from_moderator(
    conn: &mut SqliteConnection,
    family: &LookId,
    target: &FamilyTargetId,
    eligibility: &TargetEligibility,
    manifest_hash: Sha256Hex,
    restore: &RestoredHeadMetadata,
    now: i64,
) -> Result<bool> {
    if target.family != *family {
        return Err(StoreError::InvalidInput(
            "moderator target names another family".to_owned(),
        ));
    }
    if eligibility.target.look != *family
        || eligibility.target.version != target.version
        || eligibility.basis != TargetBasis::NativeFamily
        || eligibility.status != TargetEligibilityStatus::Eligible
    {
        return Err(StoreError::InvalidInput(
            "moderator target eligibility is not an eligible native-family binding".to_owned(),
        ));
    }
    if !restore.safety.accepted() {
        return Err(StoreError::InvalidInput(
            "moderator restore carries a failed safety check".to_owned(),
        ));
    }
    let publishable: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM look_versions v
         JOIN version_manifests m ON m.look_version_id = v.id
         WHERE v.look = ? AND v.version = ? AND v.status IN ('published', 'rooted')",
    )
    .bind(family.as_str())
    .bind(i64::from(target.version.get()))
    .fetch_one(&mut *conn)
    .await?;
    if publishable == 0 {
        return Err(StoreError::InvalidInput(
            "moderator target is not a publishable resolved version".to_owned(),
        ));
    }
    let current: Option<i64> =
        sqlx::query_scalar("SELECT head_version FROM model_family_heads WHERE family = ?")
            .bind(family.as_str())
            .fetch_optional(&mut *conn)
            .await?;
    let Some(current) = current else {
        return Ok(false);
    };
    record_target_eligibility(conn, eligibility, now).await?;
    insert_artifact(
        conn,
        "family_target",
        &target.to_key(),
        ArtifactBinding {
            sha256: manifest_hash,
            role: ArtifactRole::Manifest,
        },
        now,
    )
    .await?;
    let updated = sqlx::query(
        "UPDATE model_family_heads
         SET head_version = ?, source_limited = ?, numerical = ?, release_gates = ?,
             report_id = NULL, assessed_generation = ?, applicability = 'current',
             invalidated_reason = NULL, updated_at = ?
         WHERE family = ? AND head_version = ?",
    )
    .bind(i64::from(target.version.get()))
    .bind(if restore.source_limited { 1 } else { 0 })
    .bind(restore.safety.numerical.as_str())
    .bind(restore.safety.release_gates.as_str())
    .bind(i64::try_from(restore.assessed_generation.get()).unwrap_or(i64::MAX))
    .bind(now)
    .bind(family.as_str())
    .bind(current)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if updated == 0 {
        return Ok(false);
    }
    let owner = target.to_key();
    insert_dependency_edges(conn, "family_head", &owner, &eligibility.dependencies, now).await?;
    register_subject(
        conn,
        &ModelSubject::SharedFamily {
            family: family.clone(),
        },
        now,
    )
    .await?;
    record_subject_revision(
        conn,
        &SubjectKey::for_family(family),
        target.version.get(),
        SubjectRevisionRole::Target,
        Some(manifest_hash),
        None,
        now,
    )
    .await?;
    bump_publication(conn).await?;
    Ok(true)
}

impl EvidenceMembership {
    fn is_training_only(&self, kind: DependencyKind, target: &DependencyTarget) -> bool {
        fn training_only(mut roles: impl Iterator<Item = EvidenceRole>) -> bool {
            roles.next() == Some(EvidenceRole::Training)
                && roles.all(|role| role == EvidenceRole::Training)
        }
        let target = target.as_str();
        match kind {
            DependencyKind::Image => {
                !self
                    .evaluated_images
                    .iter()
                    .any(|image| image.as_str() == target)
                    && training_only(
                        self.blobs
                            .iter()
                            .filter(|entry| entry.image.as_str() == target)
                            .map(|entry| entry.role),
                    )
            }
            DependencyKind::Contribution => {
                !self
                    .evaluated_contributions
                    .iter()
                    .any(|id| id.as_str() == target)
                    && training_only(
                        self.roles
                            .iter()
                            .filter(|entry| entry.contribution.as_str() == target)
                            .map(|entry| entry.role),
                    )
            }
            DependencyKind::CaptureGroup => training_only(
                self.groups
                    .iter()
                    .filter(|entry| entry.group.as_str() == target)
                    .map(|entry| entry.role),
            ),
            _ => false,
        }
    }
}

async fn photo_loss_withdraws_owner(
    conn: &mut SqliteConnection,
    owner: DependencyOwner,
    owner_id: &str,
    kind: DependencyKind,
    target: &DependencyTarget,
) -> Result<bool> {
    let eligibility = match owner {
        DependencyOwner::Report => {
            let Ok(report) = ModelReportId::parse(owner_id) else {
                return Ok(true);
            };
            return Ok(!report_evidence(conn, &report)
                .await?
                .is_some_and(|evidence| evidence.is_training_only(kind, target)));
        }
        DependencyOwner::FamilyHead => {
            return Ok(
                family_calibration_pin(conn, &FamilyTargetId::parse(owner_id)?)
                    .await?
                    .is_none(),
            );
        }
        DependencyOwner::RealizationRevision => {
            return Ok(revision_row(conn, &RealizationRevisionId::new(owner_id)?)
                .await?
                .is_none_or(|revision| revision.body_calibration.is_none()));
        }
        DependencyOwner::TargetEligibility => {
            let snapshot = EligibilitySnapshotId::parse(owner_id)
                .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
            target_eligibility_snapshot(conn, &snapshot).await?
        }
        DependencyOwner::BodyState => return Ok(false),
        DependencyOwner::BundleRevision | DependencyOwner::CalibrationVersion => return Ok(true),
    };
    let Some(eligibility) = eligibility else {
        return Ok(true);
    };
    if eligibility.basis != TargetBasis::NativeFamily {
        return Ok(true);
    }
    Ok(
        family_calibration_pin(conn, &FamilyTargetId::parse(&eligibility.target.to_key())?)
            .await?
            .is_none(),
    )
}

#[derive(Default)]
struct InvalidationWork {
    subjects: BTreeSet<String>,
    calibration_families: BTreeSet<LookId>,
    bundle_basis_changed: bool,
}

impl InvalidationWork {
    async fn enqueue(self, conn: &mut SqliteConnection, now: i64) -> Result<bool> {
        let mut changed = false;
        for subject in self.subjects {
            if let ModelSubject::SharedFamily { family } = parse_subject(&subject)?
                && self.calibration_families.contains(&family)
            {
                continue;
            }
            note_evidence_arrival(conn, &SubjectKey::new(subject)?, now).await?;
            changed = true;
        }
        Ok(changed)
    }
}

async fn bundle_basis_subject(
    conn: &mut SqliteConnection,
    report: &DependencyTarget,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT r.subject_key FROM model_reports r
         WHERE r.id = ? AND EXISTS (
             SELECT 1 FROM model_dependencies d
             JOIN model_bundle_current b ON b.bundle_id = d.owner_id
             WHERE d.owner_kind = 'bundle_revision' AND d.kind = 'report'
               AND d.target = r.id AND d.required = 1)",
    )
    .bind(report.as_str())
    .fetch_optional(conn)
    .await?)
}

/// Fences stale inputs and withdraws claims that no longer have qualifying evidence.
pub async fn invalidate(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
    reason: InvalidationReason,
    now: i64,
) -> Result<InvalidationSummary> {
    let mut work = InvalidationWork::default();
    let summary = invalidate_inner(conn, dependency, reason, now, &mut work).await?;
    let refresh_bundle = work.bundle_basis_changed;
    if work.enqueue(conn, now).await?
        && (refresh_bundle || reason == InvalidationReason::IdentityMerge)
    {
        crate::model_events::request_refit(conn, now).await?;
    }
    Ok(summary)
}

async fn invalidate_inner(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
    reason: InvalidationReason,
    now: i64,
    work: &mut InvalidationWork,
) -> Result<InvalidationSummary> {
    let mut summary = InvalidationSummary {
        projections: 0,
        family_heads: 0,
        target_eligibilities: 0,
        bundles: 0,
        reports: 0,
    };
    record_invalidation_event(conn, dependency, reason, now).await?;
    let photo_loss = retained_calibration_evidence(dependency.kind, reason);
    if dependency.kind == DependencyKind::Report
        && let Some(subject) = bundle_basis_subject(conn, &dependency.target).await?
    {
        work.subjects.insert(subject);
        work.bundle_basis_changed = true;
    }
    let identity_merge = dependency.kind == DependencyKind::IdentityResolution
        && reason == InvalidationReason::IdentityMerge;
    let mut identity_subjects = if identity_merge {
        dependent_subjects(conn, dependency, false).await?
    } else {
        BTreeSet::new()
    };
    if !reason.withdraws() && !photo_loss {
        fence_dependency(conn, dependency.kind, &dependency.target, reason, now).await?;
        if unusable_calibration_input(reason) {
            for (owner, id) in dependent_owners(conn, dependency.kind, &dependency.target).await? {
                if owner == DependencyOwner::CalibrationVersion {
                    let id = parse_calibration_id(&id)?;
                    if expedite_calibration(conn, id, now).await? {
                        for member in calibration_members(conn, id).await? {
                            if current_calibration_binding(conn, &member.realization.body, CalibrationLane::Experimental)
                                .await? != Some(id)
                                || family_cohort(conn, &member.family, CohortRole::Seed).await?.members.iter().any(
                                    |scope| matches!(scope, CohortMember::Seed { body } if body == &member.realization.body),
                                )
                            {
                                work.calibration_families.insert(member.family);
                            }
                        }
                    }
                    let pin = calibration_dependency(id);
                    work.subjects
                        .extend(dependent_subjects(conn, &pin, false).await?);
                    fence_dependency(
                        conn,
                        DependencyKind::CalibrationVersion,
                        &DependencyTarget::calibration_version(id),
                        reason,
                        now,
                    )
                    .await?;
                }
            }
        }
        if reason != InvalidationReason::RootWeightingChange {
            work.subjects
                .extend(dependent_subjects(conn, dependency, false).await?);
        }
        return Ok(summary);
    }
    let mut queue = VecDeque::new();
    queue.push_back((dependency.kind, dependency.target.clone(), true));
    let mut visited: BTreeSet<(DependencyKind, DependencyTarget)> = BTreeSet::new();
    while let Some((kind, target, root)) = queue.pop_front() {
        if !visited.insert((kind, target.clone())) {
            continue;
        }
        if !root
            && kind == DependencyKind::Report
            && let Some(subject) = bundle_basis_subject(conn, &target).await?
        {
            work.subjects.insert(subject);
            work.bundle_basis_changed = true;
        }
        if kind == DependencyKind::CalibrationVersion {
            expedite_calibration(conn, parse_calibration_id(target.as_str())?, now).await?;
        }
        let claim_reason = if photo_loss && !reason.withdraws() {
            InvalidationReason::Exclusion
        } else {
            reason
        };
        if root && !reason.withdraws() {
            bump_dependency_generation(conn, kind, &target, reason, now).await?;
        } else if root || kind != DependencyKind::RealizationRevision {
            fence_dependency(
                conn,
                kind,
                &target,
                if root { reason } else { claim_reason },
                now,
            )
            .await?;
        }
        if !root || !photo_loss {
            summary.merge(mark_invalidated(conn, kind, &target, claim_reason, now).await?);
        }
        for (owner_kind, owner_id) in dependent_owners(conn, kind, &target).await? {
            if owner_kind == DependencyOwner::CalibrationVersion
                && (identity_merge || root && photo_loss)
            {
                let id = parse_calibration_id(&owner_id)?;
                if identity_merge {
                    for member in calibration_members(conn, id).await? {
                        identity_subjects
                            .insert(SubjectKey::for_family(&member.family).as_str().to_owned());
                    }
                }
                record_deferred_calibration_repair(conn, id, now).await?;
                continue;
            }
            if root
                && photo_loss
                && !photo_loss_withdraws_owner(conn, owner_kind, &owner_id, kind, &target).await?
            {
                continue;
            }
            if let Some((next_kind, next_target)) = owner_kind.edge(conn, owner_id).await? {
                queue.push_back((next_kind, next_target, false));
            }
        }
    }
    work.subjects.extend(identity_subjects);
    if summary.any() {
        bump_publication(conn).await?;
    }
    Ok(summary)
}

/// Advances the dependency's generation and, for versioned kinds, revokes it.
async fn fence_dependency(
    conn: &mut SqliteConnection,
    kind: DependencyKind,
    target: &DependencyTarget,
    reason: InvalidationReason,
    now: i64,
) -> Result<()> {
    bump_dependency_generation(conn, kind, target, reason, now).await?;
    if kind.is_versioned() {
        sqlx::query(
            "INSERT INTO model_revoked_dependencies (kind, target, reason, revoked_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(kind.as_str())
        .bind(target.as_str())
        .bind(reason.as_str())
        .bind(now)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn record_invalidation_event(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
    reason: InvalidationReason,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_invalidation_events (kind, target, reason, recorded_at)
         VALUES (?, ?, ?, ?)",
    )
    .bind(dependency.kind.as_str())
    .bind(dependency.target.as_str())
    .bind(reason.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn invalidate_schema_versions(
    conn: &mut SqliteConnection,
    body: &BodyId,
    versions: &[u64],
    reason: InvalidationReason,
    now: i64,
) -> Result<InvalidationSummary> {
    let prefix = format!("{body}@");
    let mut targets: BTreeSet<String> = versions
        .iter()
        .map(|version| format!("{body}@{version}"))
        .collect();
    if versions.is_empty() {
        let recorded: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT target FROM model_dependency_generations WHERE kind = ?",
        )
        .bind(DependencyKind::Schema.as_str())
        .fetch_all(&mut *conn)
        .await?;
        targets.extend(
            recorded
                .into_iter()
                .filter(|target| target.starts_with(&prefix)),
        );
        let recorded: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT target FROM model_dependencies WHERE kind = ?")
                .bind(DependencyKind::Schema.as_str())
                .fetch_all(&mut *conn)
                .await?;
        targets.extend(
            recorded
                .into_iter()
                .filter(|target| target.starts_with(&prefix)),
        );
    }
    let mut summary = InvalidationSummary {
        projections: 0,
        family_heads: 0,
        target_eligibilities: 0,
        bundles: 0,
        reports: 0,
    };
    if unusable_calibration_input(reason) {
        calibration::note_unbound_calibration_change(conn, body, now).await?;
    }
    let mut work = InvalidationWork::default();
    for target in targets {
        let dependency =
            DependencyRef::required(DependencyKind::Schema, DependencyTarget::new(target)?);
        summary.merge(invalidate_inner(conn, &dependency, reason, now, &mut work).await?);
    }
    work.subjects
        .extend(body_realization_subjects(conn, body).await?);
    work.enqueue(conn, now).await?;
    Ok(summary)
}

async fn bump_dependency_generation(
    conn: &mut SqliteConnection,
    kind: DependencyKind,
    target: &DependencyTarget,
    reason: InvalidationReason,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_dependency_generations
         (kind, target, generation, reason, updated_at)
         VALUES (?, ?, 1, ?, ?)
         ON CONFLICT (kind, target) DO UPDATE
         SET generation = model_dependency_generations.generation + 1,
             reason = excluded.reason,
             updated_at = excluded.updated_at",
    )
    .bind(kind.as_str())
    .bind(target.as_str())
    .bind(reason.as_str())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DependencyOwner {
    Report,
    RealizationRevision,
    FamilyHead,
    TargetEligibility,
    BundleRevision,
    BodyState,
    CalibrationVersion,
}

impl DependencyOwner {
    fn parse(value: &str) -> Result<Self> {
        match value {
            "report" => Ok(Self::Report),
            "realization_revision" => Ok(Self::RealizationRevision),
            "family_head" => Ok(Self::FamilyHead),
            "target_eligibility" => Ok(Self::TargetEligibility),
            "bundle_revision" => Ok(Self::BundleRevision),
            "body_state" => Ok(Self::BodyState),
            "calibration_version" => Ok(Self::CalibrationVersion),
            _ => Err(StoreError::InvalidInput(format!(
                "unknown dependency owner {value}"
            ))),
        }
    }

    async fn edge(
        self,
        conn: &mut SqliteConnection,
        id: String,
    ) -> Result<Option<(DependencyKind, DependencyTarget)>> {
        let kind = match self {
            Self::Report => DependencyKind::Report,
            Self::RealizationRevision => DependencyKind::RealizationRevision,
            Self::FamilyHead => DependencyKind::FamilyVersion,
            Self::BundleRevision => DependencyKind::BundleRevision,
            Self::BodyState => DependencyKind::BodyState,
            Self::CalibrationVersion => DependencyKind::CalibrationVersion,
            Self::TargetEligibility => {
                let snapshot = EligibilitySnapshotId::parse(&id)
                    .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
                return Ok(target_eligibility_snapshot(conn, &snapshot).await?.map(
                    |eligibility| {
                        (
                            DependencyKind::PublishedTarget,
                            DependencyTarget::published_target(&eligibility.target),
                        )
                    },
                ));
            }
        };
        Ok(Some((kind, DependencyTarget::new(id)?)))
    }
}

async fn dependent_owners(
    conn: &mut SqliteConnection,
    kind: DependencyKind,
    target: &DependencyTarget,
) -> Result<Vec<(DependencyOwner, String)>> {
    let counterpart = match kind {
        DependencyKind::FamilyVersion => Some(DependencyKind::PublishedTarget),
        DependencyKind::PublishedTarget => Some(DependencyKind::FamilyVersion),
        _ => None,
    };
    let rows = if let Some(counterpart) = counterpart {
        sqlx::query(
            "SELECT owner_kind, owner_id FROM model_dependencies
             WHERE required = 1
               AND ((kind = ? AND target = ?) OR (kind = ? AND target = ?))",
        )
        .bind(kind.as_str())
        .bind(target.as_str())
        .bind(counterpart.as_str())
        .bind(target.as_str())
        .fetch_all(&mut *conn)
        .await?
    } else {
        sqlx::query(
            "SELECT owner_kind, owner_id FROM model_dependencies
             WHERE kind = ? AND target = ? AND required = 1",
        )
        .bind(kind.as_str())
        .bind(target.as_str())
        .fetch_all(&mut *conn)
        .await?
    };
    rows.iter()
        .map(|row| {
            Ok((
                DependencyOwner::parse(row.try_get("owner_kind")?)?,
                row.try_get("owner_id")?,
            ))
        })
        .collect()
}

async fn mark_invalidated(
    conn: &mut SqliteConnection,
    kind: DependencyKind,
    target: &DependencyTarget,
    reason: InvalidationReason,
    now: i64,
) -> Result<InvalidationSummary> {
    let mut summary = InvalidationSummary {
        projections: 0,
        family_heads: 0,
        target_eligibilities: 0,
        bundles: 0,
        reports: 0,
    };
    summary.projections += sqlx::query(
        "UPDATE model_current_projections
         SET applicability = 'invalidated', invalidated_reason = ?, updated_at = ?
         WHERE selected_report_id IN (
                   SELECT owner_id FROM model_dependencies
                   WHERE owner_kind = 'report' AND kind = ? AND target = ? AND required = 1)
            OR (selected_candidate_kind = 'body_realization' AND selected_candidate_id IN (
                   SELECT owner_id FROM model_dependencies
                   WHERE owner_kind = 'realization_revision' AND kind = ? AND target = ?
                     AND required = 1))",
    )
    .bind(reason.as_str())
    .bind(now)
    .bind(kind.as_str())
    .bind(target.as_str())
    .bind(kind.as_str())
    .bind(target.as_str())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if kind == DependencyKind::Report {
        summary.projections += sqlx::query(
            "UPDATE model_current_projections
             SET applicability = 'invalidated', invalidated_reason = ?, updated_at = ?
             WHERE selected_report_id = ?",
        )
        .bind(reason.as_str())
        .bind(now)
        .bind(target.as_str())
        .execute(&mut *conn)
        .await?
        .rows_affected();
        summary.family_heads += sqlx::query(
            "UPDATE model_family_heads
             SET applicability = 'invalidated', invalidated_reason = ?, updated_at = ?
             WHERE report_id = ?",
        )
        .bind(reason.as_str())
        .bind(now)
        .bind(target.as_str())
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    if kind == DependencyKind::RealizationRevision {
        summary.projections += sqlx::query(
            "UPDATE model_current_projections
             SET applicability = 'invalidated', invalidated_reason = ?, updated_at = ?
             WHERE selected_candidate_kind = 'body_realization' AND selected_candidate_id = ?",
        )
        .bind(reason.as_str())
        .bind(now)
        .bind(target.as_str())
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    summary.family_heads += sqlx::query(
        "UPDATE model_family_heads
         SET applicability = 'invalidated', invalidated_reason = ?, updated_at = ?
         WHERE report_id IN (
                   SELECT owner_id FROM model_dependencies
                   WHERE owner_kind = 'report' AND kind = ? AND target = ? AND required = 1)
            OR EXISTS (
                   SELECT 1 FROM model_dependencies d
                   WHERE d.owner_kind = 'family_head'
                     AND d.owner_id = model_family_heads.family || '@'
                                      || model_family_heads.head_version
                     AND d.kind = ? AND d.target = ? AND d.required = 1)",
    )
    .bind(reason.as_str())
    .bind(now)
    .bind(kind.as_str())
    .bind(target.as_str())
    .bind(kind.as_str())
    .bind(target.as_str())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if kind == DependencyKind::FamilyVersion {
        summary.family_heads += sqlx::query(
            "UPDATE model_family_heads
             SET applicability = 'invalidated', invalidated_reason = ?, updated_at = ?
             WHERE family || '@' || head_version = ?",
        )
        .bind(reason.as_str())
        .bind(now)
        .bind(target.as_str())
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    let mut snapshots: BTreeSet<String> = BTreeSet::new();
    if kind == DependencyKind::PublishedTarget {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT snapshot_id FROM model_target_eligibility_current WHERE target = ?",
        )
        .bind(target.as_str())
        .fetch_all(&mut *conn)
        .await?;
        snapshots.extend(rows);
    }
    for (owner_kind, owner_id) in dependent_owners(conn, kind, target).await? {
        if owner_kind == DependencyOwner::TargetEligibility {
            snapshots.insert(owner_id);
        }
    }
    for snapshot in snapshots {
        summary.target_eligibilities += mark_eligibility_snapshot(conn, &snapshot, now).await?;
    }
    summary.bundles += sqlx::query(
        "UPDATE model_bundle_current
         SET applicability = 'invalidated', invalidated_reason = ?, updated_at = ?
         WHERE bundle_id IN (
                   SELECT owner_id FROM model_dependencies
                   WHERE owner_kind = 'bundle_revision' AND kind = ? AND target = ?
                     AND required = 1)
            OR bundle_id IN (
                   SELECT r.bundle_id FROM model_bundle_revision_realizations r
                   WHERE r.realization_id IN (
                       SELECT owner_id FROM model_dependencies
                       WHERE owner_kind = 'realization_revision' AND kind = ? AND target = ?
                         AND required = 1))",
    )
    .bind(reason.as_str())
    .bind(now)
    .bind(kind.as_str())
    .bind(target.as_str())
    .bind(kind.as_str())
    .bind(target.as_str())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if kind == DependencyKind::BundleRevision {
        summary.bundles += sqlx::query(
            "UPDATE model_bundle_current
             SET applicability = 'invalidated', invalidated_reason = ?, updated_at = ?
             WHERE bundle_id = ?",
        )
        .bind(reason.as_str())
        .bind(now)
        .bind(target.as_str())
        .execute(&mut *conn)
        .await?
        .rows_affected();
    }
    let reports: i64 = sqlx::query_scalar(
        "SELECT COUNT(DISTINCT owner_id) FROM model_dependencies
         WHERE owner_kind = 'report' AND kind = ? AND target = ? AND required = 1",
    )
    .bind(kind.as_str())
    .bind(target.as_str())
    .fetch_one(&mut *conn)
    .await?;
    summary.reports = u64::try_from(reports).unwrap_or(0);
    Ok(summary)
}

async fn mark_eligibility_snapshot(
    conn: &mut SqliteConnection,
    snapshot: &str,
    now: i64,
) -> Result<u64> {
    let id = EligibilitySnapshotId::parse(snapshot)
        .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
    let Some(mut eligibility) = target_eligibility_snapshot(conn, &id).await? else {
        return Ok(0);
    };
    eligibility.status = TargetEligibilityStatus::Invalidated;
    if !eligibility
        .reasons
        .contains(&TargetEligibilityReason::DependencyInvalidated)
    {
        eligibility
            .reasons
            .push(TargetEligibilityReason::DependencyInvalidated);
    }
    let new_id = insert_eligibility_snapshot(conn, &eligibility, now).await?;
    Ok(sqlx::query(
        "UPDATE model_target_eligibility_current
         SET snapshot_id = ?, updated_at = ?
         WHERE target = ? AND snapshot_id = ?",
    )
    .bind(new_id.to_hex())
    .bind(now)
    .bind(eligibility.target.to_key())
    .bind(snapshot)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

async fn bump_publication(conn: &mut SqliteConnection) -> Result<()> {
    sqlx::query("UPDATE publication SET generation = generation + 1 WHERE id = 1")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

pub async fn write_diagnostic_image_stats(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    stats: &DiagnosticImageStats,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_diagnostic_image_stats
         (subject_key, image_id, rms_de, z, verdict, reason, weight_components, computed_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (subject_key, image_id) DO UPDATE
         SET rms_de = excluded.rms_de,
             z = excluded.z,
             verdict = excluded.verdict,
             reason = excluded.reason,
             weight_components = excluded.weight_components,
             computed_at = excluded.computed_at",
    )
    .bind(subject.as_str())
    .bind(stats.image.as_str())
    .bind(stats.rms_de)
    .bind(stats.z)
    .bind(stats.verdict.as_str())
    .bind(stats.reason.as_deref())
    .bind(serde_json::to_string(&stats.weight_components)?)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn diagnostic_image_stats(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<Vec<DiagnosticImageStats>> {
    let rows = sqlx::query(
        "SELECT image_id, rms_de, z, verdict, reason, weight_components
         FROM model_diagnostic_image_stats WHERE subject_key = ? ORDER BY image_id",
    )
    .bind(subject.as_str())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(DiagnosticImageStats {
                image: ImageRef::new(row.try_get::<String, _>("image_id")?)?,
                rms_de: row.try_get("rms_de")?,
                z: row.try_get("z")?,
                verdict: DiagnosticVerdict::parse(row.try_get::<String, _>("verdict")?.as_str())?,
                reason: row.try_get("reason")?,
                weight_components: serde_json::from_str(
                    &row.try_get::<String, _>("weight_components")?,
                )?,
            })
        })
        .collect()
}

pub async fn clear_diagnostic_image_stats(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
) -> Result<()> {
    sqlx::query("DELETE FROM model_diagnostic_image_stats WHERE subject_key = ?")
        .bind(subject.as_str())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Finds a completed experimental pass whose pure inputs and full diagnostic
/// output both match. The caller supplies the fingerprint of the current table.
pub async fn find_experimental_consistency_pass(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    input: &Sha256Hex,
    output: &Sha256Hex,
) -> Result<Option<i64>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM model_experimental_consistency_passes
         WHERE subject_key = ? AND input_digest = ? AND output_digest = ?
         ORDER BY id DESC LIMIT 1",
    )
    .bind(subject.as_str())
    .bind(input.to_hex())
    .bind(output.to_hex())
    .fetch_optional(&mut *conn)
    .await?)
}

/// Records an actual scoring transition in the caller's diagnostic write transaction.
pub async fn record_experimental_consistency_pass(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    input: &Sha256Hex,
    prior: &Sha256Hex,
    output: &Sha256Hex,
    now: i64,
) -> Result<i64> {
    Ok(sqlx::query_scalar(
        "INSERT INTO model_experimental_consistency_passes
         (subject_key, input_digest, prior_digest, output_digest, recorded_at)
         VALUES (?, ?, ?, ?, ?) RETURNING id",
    )
    .bind(subject.as_str())
    .bind(input.to_hex())
    .bind(prior.to_hex())
    .bind(output.to_hex())
    .bind(now)
    .fetch_one(&mut *conn)
    .await?)
}

/// Attaches an actual running job attempt to a pass in the caller's transaction.
/// Zero scored images means that the job's contribution was not scored.
pub async fn attach_experimental_consistency_job(
    conn: &mut SqliteConnection,
    lease: JobLease<'_>,
    pass: i64,
    scored_images: usize,
) -> Result<bool> {
    if !lease_valid(conn, lease).await? {
        return Ok(false);
    }
    let scored_images = i64::try_from(scored_images)
        .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
    let result = sqlx::query(
        "INSERT INTO model_experimental_consistency_jobs
         (job_id, attempts, pass_id, scored_images)
         VALUES (?, ?, ?, ?)
         ON CONFLICT (job_id, attempts) DO NOTHING",
    )
    .bind(lease.job.as_str())
    .bind(lease.attempts)
    .bind(pass)
    .bind(scored_images)
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() == 0 {
        let existing: (i64, i64) = sqlx::query_as(
            "SELECT pass_id, scored_images FROM model_experimental_consistency_jobs
             WHERE job_id = ? AND attempts = ?",
        )
        .bind(lease.job.as_str())
        .bind(lease.attempts)
        .fetch_one(&mut *conn)
        .await?;
        if existing != (pass, scored_images) {
            return Err(StoreError::InvalidInput(
                "conflicting experimental consistency job attachment".to_owned(),
            ));
        }
    }
    Ok(true)
}

/// Reserves a subject for the current job attempt, replacing only a stale owner.
pub async fn claim_experimental_consistency_scope(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    lease: JobLease<'_>,
    now: i64,
) -> Result<bool> {
    let result = sqlx::query(
        "INSERT INTO model_experimental_consistency_work (subject_key, job_id, attempts)
         SELECT ?, id, attempts FROM jobs
         WHERE id = ? AND attempts = ? AND status = 'running'
           AND (locked_until IS NULL OR locked_until > ?)
         ON CONFLICT (subject_key) DO UPDATE
         SET job_id = excluded.job_id, attempts = excluded.attempts
         WHERE (model_experimental_consistency_work.job_id = excluded.job_id
                AND model_experimental_consistency_work.attempts = excluded.attempts)
            OR NOT EXISTS (
                SELECT 1 FROM jobs
                WHERE id = model_experimental_consistency_work.job_id
                  AND attempts = model_experimental_consistency_work.attempts
                  AND status = 'running'
                  AND (locked_until IS NULL OR locked_until > ?)
            )",
    )
    .bind(subject.as_str())
    .bind(lease.job.as_str())
    .bind(lease.attempts)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Checks that the running job attempt still owns this subject.
pub async fn owns_experimental_consistency_scope(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    lease: JobLease<'_>,
) -> Result<bool> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_experimental_consistency_work w
         JOIN jobs j ON j.id = w.job_id AND j.attempts = w.attempts
         WHERE w.subject_key = ? AND w.job_id = ? AND w.attempts = ?
           AND j.status = 'running'",
    )
    .bind(subject.as_str())
    .bind(lease.job.as_str())
    .bind(lease.attempts)
    .fetch_one(&mut *conn)
    .await?;
    Ok(count == 1)
}

/// Releases only the named owner, even if its job has since lost the lease.
pub async fn release_experimental_consistency_scope(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    lease: JobLease<'_>,
) -> Result<()> {
    sqlx::query(
        "DELETE FROM model_experimental_consistency_work
         WHERE subject_key = ? AND job_id = ? AND attempts = ?",
    )
    .bind(subject.as_str())
    .bind(lease.job.as_str())
    .bind(lease.attempts)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

fn candidate_columns(candidate: &ModelVersionId) -> (String, String, String) {
    match candidate {
        ModelVersionId::SharedFamily { target } => (
            ModelVersionKind::SharedFamily.as_str().to_owned(),
            target.to_key(),
            target.to_key(),
        ),
        ModelVersionId::BodyRealization { realization } => (
            ModelVersionKind::BodyRealization.as_str().to_owned(),
            RealizationRevisionId::for_version(realization).to_string(),
            realization.target.to_key(),
        ),
    }
}

pub async fn write_qualified_image_stats(
    conn: &mut SqliteConnection,
    write: &QualifiedImageWrite<'_>,
    now: i64,
) -> Result<QualifiedImageOutcome> {
    if !lease_valid(conn, write.lease).await? {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::LeaseLost,
        ));
    }
    if !sources_current(conn, write.sources).await? {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::SupersededSources,
        ));
    }
    let Some(stored) = report(conn, write.report).await? else {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::UnknownReport(*write.report),
        ));
    };
    if !matches!(stored.report.outcome, AssessmentOutcome::Pass) {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::ReportNotPass(stored.report.outcome),
        ));
    }
    if stored.report.subject.key().as_str() != write.subject.as_str() {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::SubjectMismatch,
        ));
    }
    if &stored.report.candidate != write.candidate {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::CandidateMismatch,
        ));
    }
    if stored.report.scope.key().as_str() != write.scope_key.as_str() {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::ScopeMismatch,
        ));
    }
    if !report_current(conn, write.report).await? {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::ReportInapplicable(*write.report),
        ));
    }
    if let Some(rejection) =
        verify_owner_snapshot(conn, "report", &write.report.to_hex(), write.snapshot).await?
    {
        return Ok(QualifiedImageOutcome::Rejected(match rejection {
            SelectionRejection::DependencyAdvanced(dependency) => {
                QualifiedImageRejection::DependencyAdvanced(dependency)
            }
            SelectionRejection::DependencyUnregistered(dependency) => {
                QualifiedImageRejection::DependencyUnregistered(dependency)
            }
            _ => unreachable!("owner snapshot checks only dependency rejections"),
        }));
    }
    if let ModelVersionId::BodyRealization { realization } = write.candidate {
        let revision = RealizationRevisionId::for_version(realization);
        let Some(stored_revision) = realization_revision(conn, &revision).await? else {
            return Ok(QualifiedImageOutcome::Rejected(
                QualifiedImageRejection::CandidateMismatch,
            ));
        };
        if stored_revision.status != RealizationStatus::Candidate
            || !stored_revision.safety.accepted()
        {
            return Ok(QualifiedImageOutcome::Rejected(
                QualifiedImageRejection::CandidateMismatch,
            ));
        }
        if revision_invalidated(conn, &revision).await? {
            return Ok(QualifiedImageOutcome::Rejected(
                QualifiedImageRejection::Invalidated,
            ));
        }
        if let Some(rejection) = verify_owner_snapshot(
            conn,
            "realization_revision",
            revision.as_str(),
            write.snapshot,
        )
        .await?
        {
            return Ok(QualifiedImageOutcome::Rejected(match rejection {
                SelectionRejection::DependencyAdvanced(dependency) => {
                    QualifiedImageRejection::DependencyAdvanced(dependency)
                }
                SelectionRejection::DependencyUnregistered(dependency) => {
                    QualifiedImageRejection::DependencyUnregistered(dependency)
                }
                SelectionRejection::RevokedDependency(dependency) => {
                    QualifiedImageRejection::RevokedDependency(dependency)
                }
                _ => unreachable!("owner snapshot checks only dependency rejections"),
            }));
        }
    }
    let Some(projection) = current_projection(
        conn,
        write.subject,
        ProjectionUse::QualifiedMatch,
        stored.report.capability,
        write.scope_key,
    )
    .await?
    else {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::NotCurrent,
        ));
    };
    if !projection.applicability.is_current()
        || projection.selected_report != Some(*write.report)
        || projection.selected_candidate.as_ref() != Some(write.candidate)
    {
        return Ok(QualifiedImageOutcome::Rejected(
            QualifiedImageRejection::NotCurrent,
        ));
    }
    let (candidate_kind, candidate_id, candidate_target) = candidate_columns(write.candidate);
    sqlx::query(
        "INSERT INTO model_qualified_image_stats
         (subject_key, candidate_kind, candidate_id, candidate_target, scope_key, image_id,
          rms_de, z, verdict, reason, weight_components, report_id, computed_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (subject_key, candidate_kind, candidate_id, candidate_target, scope_key,
                      image_id)
         DO UPDATE
         SET rms_de = excluded.rms_de,
             z = excluded.z,
             verdict = excluded.verdict,
             reason = excluded.reason,
             weight_components = excluded.weight_components,
             report_id = excluded.report_id,
             computed_at = excluded.computed_at",
    )
    .bind(write.subject.as_str())
    .bind(candidate_kind)
    .bind(candidate_id)
    .bind(candidate_target)
    .bind(write.scope_key.as_str())
    .bind(write.stats.image.as_str())
    .bind(write.stats.rms_de)
    .bind(write.stats.z)
    .bind(write.stats.verdict.as_str())
    .bind(write.stats.reason.as_deref())
    .bind(serde_json::to_string(&write.stats.weight_components)?)
    .bind(write.report.to_hex())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(QualifiedImageOutcome::Written)
}

pub async fn write_qualified_image_stats_fenced(
    pool: &SqlitePool,
    write: &QualifiedImageWrite<'_>,
    now: i64,
) -> Result<QualifiedImageOutcome> {
    let mut tx = begin_immediate(pool).await?;
    let outcome = write_qualified_image_stats(&mut tx, write, now).await?;
    tx.commit().await?;
    Ok(outcome)
}

pub async fn qualified_image_stats(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    candidate: &ModelVersionId,
    scope_key: &ScopeKey,
) -> Result<Vec<QualifiedImageStats>> {
    let (candidate_kind, candidate_id, candidate_target) = candidate_columns(candidate);
    let rows = sqlx::query(
        "SELECT image_id, rms_de, z, verdict, reason, weight_components
         FROM model_qualified_image_stats
         WHERE subject_key = ? AND candidate_kind = ? AND candidate_id = ?
           AND candidate_target = ? AND scope_key = ?
         ORDER BY image_id",
    )
    .bind(subject.as_str())
    .bind(candidate_kind)
    .bind(candidate_id)
    .bind(candidate_target)
    .bind(scope_key.as_str())
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            Ok(QualifiedImageStats {
                image: ImageRef::new(row.try_get::<String, _>("image_id")?)?,
                rms_de: row.try_get("rms_de")?,
                z: row.try_get("z")?,
                verdict: DiagnosticVerdict::parse(row.try_get::<String, _>("verdict")?.as_str())?,
                reason: row.try_get("reason")?,
                weight_components: serde_json::from_str(
                    &row.try_get::<String, _>("weight_components")?,
                )?,
            })
        })
        .collect()
}

pub async fn clear_qualified_image_stats(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    candidate: &ModelVersionId,
    scope_key: &ScopeKey,
) -> Result<()> {
    let (candidate_kind, candidate_id, candidate_target) = candidate_columns(candidate);
    sqlx::query(
        "DELETE FROM model_qualified_image_stats
         WHERE subject_key = ? AND candidate_kind = ? AND candidate_id = ?
           AND candidate_target = ? AND scope_key = ?",
    )
    .bind(subject.as_str())
    .bind(candidate_kind)
    .bind(candidate_id)
    .bind(candidate_target)
    .bind(scope_key.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// The inputs a selected version was fitted and assessed from, apart from consistency
/// verdicts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionInputs(Sha256Hex);

/// Digest of the dependency closure behind `report`. The edges of the reports, fitted
/// versions and body states it reaches stand in for their identities, and gauges are left
/// out as fit outputs. Verdicts are not dependencies, so a refit that changed only
/// verdicts keeps the digest.
pub async fn selection_inputs(
    conn: &mut SqliteConnection,
    report: &ModelReportId,
) -> Result<SelectionInputs> {
    let mut queue = VecDeque::from([("report", report.to_hex())]);
    let mut owners = BTreeSet::new();
    let mut leaves = BTreeSet::new();
    while let Some((owner_kind, owner_id)) = queue.pop_front() {
        if !owners.insert((owner_kind, owner_id.clone())) {
            continue;
        }
        for dependency in dependencies(conn, owner_kind, &owner_id).await? {
            let owner = match dependency.kind {
                DependencyKind::Gauge => continue,
                DependencyKind::Report => "report",
                DependencyKind::RealizationRevision => "realization_revision",
                DependencyKind::FamilyVersion => "family_head",
                DependencyKind::BodyState => "body_state",
                DependencyKind::BundleRevision => "bundle_revision",
                DependencyKind::CalibrationVersion => {
                    let generation = dependency_generation(conn, &dependency).await?;
                    leaves.insert((
                        dependency.kind.as_str(),
                        dependency.target.as_str().to_owned(),
                        generation,
                    ));
                    "calibration_version"
                }
                _ => {
                    let generation = dependency_generation(conn, &dependency).await?;
                    leaves.insert((
                        dependency.kind.as_str(),
                        dependency.target.as_str().to_owned(),
                        generation,
                    ));
                    continue;
                }
            };
            queue.push_back((owner, dependency.target.as_str().to_owned()));
        }
    }
    let mut hasher = Sha256::new();
    for (kind, target, generation) in &leaves {
        hasher.update(kind.as_bytes());
        hasher.update([0]);
        hasher.update(target.as_bytes());
        hasher.update([0]);
        match generation {
            Some(generation) => hasher.update(generation.to_le_bytes()),
            None => hasher.update([0xff; 8]),
        }
    }
    Ok(SelectionInputs(Sha256Hex::from_bytes(
        hasher.finalize().into(),
    )))
}

/// The qualification event the latest qualified rescoring of one subject and scope
/// answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RescoringPass {
    /// The selected report that caused the pass.
    pub report: ModelReportId,
    pub inputs: SelectionInputs,
    /// The selection of the previous pass that wrote verdicts.
    pub prior: Option<ModelReportId>,
}

pub async fn rescoring_pass(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    scope_key: &ScopeKey,
) -> Result<Option<RescoringPass>> {
    let row = sqlx::query(
        "SELECT report_id, inputs, prior_report_id FROM model_rescoring_passes
         WHERE subject_key = ? AND scope_key = ?",
    )
    .bind(subject.as_str())
    .bind(scope_key.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let report_id = |column: &str| -> Result<ModelReportId> {
        ModelReportId::parse(&row.try_get::<String, _>(column)?)
            .map_err(|error| StoreError::InvalidInput(error.to_string()))
    };
    let inputs = Sha256Hex::parse(&row.try_get::<String, _>("inputs")?)
        .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
    Ok(Some(RescoringPass {
        report: report_id("report_id")?,
        inputs: SelectionInputs(inputs),
        prior: match row.try_get::<Option<String>, _>("prior_report_id")? {
            Some(_) => Some(report_id("prior_report_id")?),
            None => None,
        },
    }))
}

pub async fn record_rescoring_pass(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    scope_key: &ScopeKey,
    pass: &RescoringPass,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_rescoring_passes
         (subject_key, scope_key, report_id, inputs, prior_report_id, recorded_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (subject_key, scope_key) DO UPDATE
         SET report_id = excluded.report_id,
             inputs = excluded.inputs,
             prior_report_id = excluded.prior_report_id,
             recorded_at = excluded.recorded_at",
    )
    .bind(subject.as_str())
    .bind(scope_key.as_str())
    .bind(pass.report.to_hex())
    .bind(pass.inputs.0.to_hex())
    .bind(pass.prior.map(ModelReportId::to_hex))
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Copies the verdicts `from` holds in `scope_key` to `to` under `report`, keeping any
/// verdict `to` already holds. Returns the number of verdicts copied.
pub async fn inherit_qualified_image_stats(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    scope_key: &ScopeKey,
    from: &ModelVersionId,
    to: &ModelVersionId,
    report: &ModelReportId,
) -> Result<u64> {
    let (from_kind, from_id, from_target) = candidate_columns(from);
    let (to_kind, to_id, to_target) = candidate_columns(to);
    Ok(sqlx::query(
        "INSERT INTO model_qualified_image_stats
         (subject_key, candidate_kind, candidate_id, candidate_target, scope_key, image_id,
          rms_de, z, verdict, reason, weight_components, report_id, computed_at)
         SELECT subject_key, ?, ?, ?, scope_key, image_id, rms_de, z, verdict, reason,
                weight_components, ?, computed_at
         FROM model_qualified_image_stats
         WHERE subject_key = ? AND candidate_kind = ? AND candidate_id = ?
           AND candidate_target = ? AND scope_key = ?
         ON CONFLICT (subject_key, candidate_kind, candidate_id, candidate_target, scope_key,
                      image_id)
         DO NOTHING",
    )
    .bind(to_kind)
    .bind(to_id)
    .bind(to_target)
    .bind(report.to_hex())
    .bind(subject.as_str())
    .bind(from_kind)
    .bind(from_id)
    .bind(from_target)
    .bind(scope_key.as_str())
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// The images quarantined before a scoring of `candidate` in `scope_key`. An image's
/// state is its verdict under `candidate`, else under the selection of the subject's
/// latest rescoring pass when that is another version, else under the pass's prior.
pub async fn prior_qualified_quarantines(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    candidate: &ModelVersionId,
    scope_key: &ScopeKey,
) -> Result<BTreeSet<ImageRef>> {
    let mut verdicts: BTreeMap<ImageRef, DiagnosticVerdict> =
        qualified_image_stats(conn, subject, candidate, scope_key)
            .await?
            .into_iter()
            .map(|stat| (stat.image, stat.verdict))
            .collect();
    if let Some(pass) = rescoring_pass(conn, subject, scope_key).await? {
        for fallback in [Some(pass.report), pass.prior].into_iter().flatten() {
            let Some(stored) = report(conn, &fallback).await? else {
                continue;
            };
            if &stored.report.candidate == candidate {
                continue;
            }
            for stat in
                qualified_image_stats(conn, subject, &stored.report.candidate, scope_key).await?
            {
                verdicts.entry(stat.image).or_insert(stat.verdict);
            }
        }
    }
    Ok(verdicts
        .into_iter()
        .filter(|(_, verdict)| *verdict == DiagnosticVerdict::Quarantined)
        .map(|(image, _)| image)
        .collect())
}

pub async fn subjects(conn: &mut SqliteConnection) -> Result<Vec<ModelSubject>> {
    let keys: Vec<String> = sqlx::query_scalar("SELECT key FROM model_subjects ORDER BY key")
        .fetch_all(&mut *conn)
        .await?;
    keys.iter().map(|key| parse_subject(key)).collect()
}

pub async fn family_heads(conn: &mut SqliteConnection) -> Result<Vec<FamilyHead>> {
    let families: Vec<String> =
        sqlx::query_scalar("SELECT family FROM model_family_heads ORDER BY family")
            .fetch_all(&mut *conn)
            .await?;
    let mut heads = Vec::new();
    for family in families {
        if let Some(head) = family_head(conn, &look_id(&family)?).await? {
            heads.push(head);
        }
    }
    Ok(heads)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptedFamilyVersionStatus {
    Provisional,
    Published,
    Rooted,
    Deprecated,
    Invalidated(InvalidationReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedFamilyVersion {
    pub target: FamilyTargetId,
    pub accepted_at: i64,
    pub status: AcceptedFamilyVersionStatus,
}

/// Family versions accepted by a successful seed, advance or moderator revert.
pub async fn accepted_family_versions(
    conn: &mut SqliteConnection,
    family: Option<&LookId>,
) -> Result<Vec<AcceptedFamilyVersion>> {
    let rows = sqlx::query(
        "SELECT s.family AS family, r.revision AS version, r.recorded_at AS accepted_at,
                v.status AS look_status,
                h.applicability AS head_applicability,
                h.invalidated_reason AS head_reason,
                d.reason AS revoked_reason
         FROM model_subject_revisions r
         JOIN model_subjects s ON s.key = r.subject_key
         JOIN look_versions v ON v.look = s.family AND v.version = r.revision
         LEFT JOIN model_family_heads h
                ON h.family = s.family AND h.head_version = r.revision
         LEFT JOIN model_revoked_dependencies d
                ON d.kind = 'family_version' AND d.target = s.family || '@' || r.revision
         WHERE s.kind = 'shared_family' AND r.role = 'target'
           AND (?1 IS NULL OR s.family = ?1)
         ORDER BY s.family, r.revision",
    )
    .bind(family.map(LookId::as_str))
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let family = look_id(&row.try_get::<String, _>("family")?)?;
            let version = u32::try_from(row.try_get::<i64, _>("version")?)
                .ok()
                .and_then(TargetVersion::new)
                .ok_or_else(|| StoreError::InvalidInput("invalid accepted version".to_owned()))?;
            let head_applicability: Option<String> = row.try_get("head_applicability")?;
            let head_reason: Option<String> = row.try_get("head_reason")?;
            let revoked_reason: Option<String> = row.try_get("revoked_reason")?;
            let head_applicability = head_applicability
                .map(|applicability| parse_applicability(&applicability, head_reason.as_deref()))
                .transpose()?;
            let status = if let Some(Applicability::Invalidated { reason }) = head_applicability {
                AcceptedFamilyVersionStatus::Invalidated(reason)
            } else if let Some(reason) = revoked_reason {
                AcceptedFamilyVersionStatus::Invalidated(InvalidationReason::parse(&reason)?)
            } else {
                match row.try_get::<String, _>("look_status")?.as_str() {
                    "provisional" => AcceptedFamilyVersionStatus::Provisional,
                    "published" => AcceptedFamilyVersionStatus::Published,
                    "rooted" => AcceptedFamilyVersionStatus::Rooted,
                    "deprecated" => AcceptedFamilyVersionStatus::Deprecated,
                    other => {
                        return Err(StoreError::InvalidInput(format!(
                            "unknown look version status `{other}`"
                        )));
                    }
                }
            };
            Ok(AcceptedFamilyVersion {
                target: FamilyTargetId { family, version },
                accepted_at: row.try_get("accepted_at")?,
                status,
            })
        })
        .collect()
}

pub async fn accepted_family_version(
    conn: &mut SqliteConnection,
    family: &LookId,
    version: TargetVersion,
) -> Result<Option<AcceptedFamilyVersion>> {
    Ok(accepted_family_versions(conn, Some(family))
        .await?
        .into_iter()
        .find(|accepted| accepted.target.version == version))
}

pub async fn current_projections_all(
    conn: &mut SqliteConnection,
) -> Result<Vec<looklab_schema::CurrentProjection>> {
    let rows = sqlx::query(
        "SELECT subject_key, \"use\", capability, scope_key, selected_report_id,
                selected_candidate_kind, selected_candidate_id, selected_candidate_target,
                selected_candidate_version, pending_generation, applicability,
                invalidated_reason
         FROM model_effective_projections
         ORDER BY subject_key, \"use\", capability, scope_key",
    )
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(projection_from_row).collect()
}

pub async fn report_ids(conn: &mut SqliteConnection) -> Result<Vec<ModelReportId>> {
    let ids: Vec<String> =
        sqlx::query_scalar("SELECT id FROM model_reports ORDER BY created_at, id")
            .fetch_all(&mut *conn)
            .await?;
    ids.iter().map(|id| report_id(id)).collect()
}

pub async fn reports(conn: &mut SqliteConnection) -> Result<Vec<StoredReport>> {
    let mut reports = Vec::new();
    for id in report_ids(conn).await? {
        if let Some(stored) = report(conn, &id).await? {
            reports.push(stored);
        }
    }
    Ok(reports)
}

pub async fn realization_revisions(
    conn: &mut SqliteConnection,
    subject: Option<&SubjectKey>,
) -> Result<Vec<StoredRealizationRevision>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM model_realization_revisions
         WHERE (? IS NULL OR subject_key = ?)
         ORDER BY subject_key, version",
    )
    .bind(subject.map(SubjectKey::as_str))
    .bind(subject.map(SubjectKey::as_str))
    .fetch_all(&mut *conn)
    .await?;
    let mut revisions = Vec::new();
    for id in rows {
        let id = RealizationRevisionId::new(id)?;
        if let Some(revision) = realization_revision(conn, &id).await? {
            revisions.push(revision);
        }
    }
    Ok(revisions)
}

pub async fn legacy_scopes(conn: &mut SqliteConnection) -> Result<Vec<LegacyScope>> {
    let rows = sqlx::query(
        "SELECT kind, target, family, body, reason FROM model_legacy_scopes
         ORDER BY kind, target",
    )
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let family: Option<String> = row.try_get("family")?;
            let body: Option<String> = row.try_get("body")?;
            Ok(LegacyScope {
                kind: LegacyScopeKind::parse(row.try_get::<String, _>("kind")?.as_str())?,
                target: LegacyTarget::new(row.try_get::<String, _>("target")?)?,
                family: family.map(|value| look_id(&value)).transpose()?,
                body: body.map(|value| body_id(&value)).transpose()?,
                applicability: Applicability::Unassessed,
                reason: LegacyScopeReason::parse(row.try_get::<String, _>("reason")?.as_str())?,
            })
        })
        .collect()
}

pub async fn family_release_hash(
    conn: &mut SqliteConnection,
    target: &FamilyTargetId,
) -> Result<Option<Sha256Hex>> {
    let manifest: Option<String> = sqlx::query_scalar(
        "SELECT m.artifacts FROM version_manifests m JOIN look_versions v ON v.id = m.look_version_id
         WHERE v.look = ? AND v.version = ?",
    )
    .bind(target.family.as_str())
    .bind(i64::from(target.version.get()))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(manifest) = manifest else {
        return Ok(None);
    };
    let artifacts: Vec<crate::admin::ManifestArtifact> = serde_json::from_str(&manifest)?;
    artifacts
        .iter()
        .find(|artifact| artifact.name == looklab_publish::RELEASE_ARTIFACT)
        .map(|artifact| {
            Sha256Hex::parse(&artifact.sha256)
                .map_err(|error| StoreError::InvalidInput(error.to_string()))
        })
        .transpose()
}

pub async fn insert_bundle_revision(
    conn: &mut SqliteConnection,
    bundle: &NewBundleRevision<'_>,
    now: i64,
) -> Result<MatchBundleRevisionId> {
    let revision = MatchBundleRevision::parse_manifest(bundle.manifest, now)?;
    if revision.body != *bundle.body {
        return Err(StoreError::InvalidInput(
            "bundle manifest body does not match the requested body".to_owned(),
        ));
    }
    if revision.epoch.get() != bundle.epoch {
        return Err(StoreError::InvalidInput(
            "bundle manifest epoch does not match the requested epoch".to_owned(),
        ));
    }
    if revision.body_realization_params_version != revision.body_state_version.get() {
        return Err(StoreError::InvalidInput(
            "bundle body parameters do not match the body state version".to_owned(),
        ));
    }
    let mut sims = BTreeSet::new();
    let Some(bundle_body_state) =
        body_state(conn, &revision.body, revision.body_state_version).await?
    else {
        return Err(StoreError::UnknownBodyState {
            body: revision.body.clone(),
            version: revision.body_state_version,
        });
    };
    for sim in &revision.sims {
        if !sims.insert(&sim.native_sim) {
            return Err(StoreError::InvalidInput(
                "a bundle revision lists one entry per native sim".to_owned(),
            ));
        }
        let target_exists: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM look_versions WHERE look = ? AND version = ?")
                .bind(sim.family_version.family.as_str())
                .bind(i64::from(sim.family_version.version.get()))
                .fetch_one(&mut *conn)
                .await?;
        if target_exists == 0 {
            return Err(StoreError::UnknownFamilyTarget(sim.family_version.clone()));
        }
        let Some(realization) = realization_revision(conn, &sim.realization).await? else {
            return Err(StoreError::InvalidInput(format!(
                "unknown realization revision {}",
                sim.realization
            )));
        };
        let artifact = |role: ArtifactRole| {
            realization
                .artifacts
                .iter()
                .find(|artifact| artifact.role == role)
                .map(|artifact| artifact.sha256)
        };
        if realization.subject.body != revision.body
            || realization.subject.epoch.get() != revision.epoch.get()
            || realization.subject.native_sim != sim.native_sim
            || realization.target != sim.family_version
            || realization.body_state_version != revision.body_state_version
            || realization.input_transform_version != revision.input_transform_version
            || realization.control_response_version != sim.control_response_version
            || !looklab_publish::realization_version_stamp_matches(
                sim,
                &revision,
                realization.version.get(),
            )
            || realization.clip_k != sim.clip_k
            || artifact(ArtifactRole::Look) != Some(sim.base_artifact)
            || artifact(ArtifactRole::ControlResponse) != Some(sim.control_response)
            || artifact(ArtifactRole::Covariance) != sim.covariance
            || artifact(ArtifactRole::RealizationParams) != sim.realization_params
            || sim.body_params != Some(bundle_body_state.pins.body_params.sha256)
            || realization.status != RealizationStatus::Candidate
            || realization.estimator == RealizationEstimator::Diagnostic
            || !realization.safety.accepted()
        {
            return Err(StoreError::InvalidInput(format!(
                "bundle sim {} does not match its realization revision and body state",
                sim.native_sim
            )));
        }
        if let Some(weights) = &sim.weights {
            let release_hash = family_release_hash(conn, &sim.family_version).await?;
            if weights.basis.family_release != release_hash {
                return Err(StoreError::InvalidInput(
                    "bundle weight basis names another family release".to_owned(),
                ));
            }
            let mut reports = BTreeMap::new();
            for (encoding, cells) in &weights.basis.by_encoding {
                for (cell, entry) in cells {
                    match entry.evidence {
                        looklab_schema::WeightEvidence::OwnReport(id) => {
                            if let std::collections::btree_map::Entry::Vacant(cached) =
                                reports.entry((*encoding, id))
                            {
                                let Some(stored) = report(conn, &id).await? else {
                                    return Err(StoreError::InvalidInput(
                                        "bundle weight basis names an unknown report".to_owned(),
                                    ));
                                };
                                if !matches!(&stored.report.candidate, ModelVersionId::BodyRealization { realization }
                                if RealizationRevisionId::for_version(realization) == sim.realization)
                                    || stored.report.capability
                                        != QualificationCapability::NativePrediction
                                    || stored.report.scope.output_encoding != *encoding
                                    || !report_current(conn, &id).await?
                                {
                                    return Err(StoreError::InvalidInput(
                                        "bundle weight basis names an inapplicable report"
                                            .to_owned(),
                                    ));
                                }
                                cached.insert(stored.report.native_discrepancy);
                            }
                            if !reports[&(*encoding, id)].0.iter().any(|discrepancy| {
                                &discrepancy.cell == cell
                                    && discrepancy.moment() == Some(entry.moment)
                            }) {
                                return Err(StoreError::InvalidInput(
                                    "bundle weight basis differs from the native report".to_owned(),
                                ));
                            }
                        }
                        looklab_schema::WeightEvidence::FamilyTransfer
                            if release_hash.is_none() =>
                        {
                            return Err(StoreError::InvalidInput(
                                "bundle transfer basis has no family release".to_owned(),
                            ));
                        }
                        looklab_schema::WeightEvidence::FamilyTransfer => {}
                    }
                }
            }
        }
    }
    let id = revision.id;
    let inserted = sqlx::query(
        "INSERT INTO model_bundle_revisions (id, body, epoch, manifest, created_at)
         VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(id.to_hex())
    .bind(bundle.body.as_str())
    .bind(i64::from(bundle.epoch))
    .bind(bundle.manifest)
    .bind(now)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    for artifact in bundle.artifacts {
        insert_artifact(conn, "bundle_revision", &id.to_hex(), *artifact, now).await?;
    }
    let mut edges = bundle.dependencies.to_vec();
    let body_dependency = DependencyRef::required(
        DependencyKind::BodyState,
        DependencyTarget::body_state(&revision.body, revision.body_state_version),
    );
    if !edges.contains(&body_dependency) {
        edges.push(body_dependency);
    }
    for sim in &revision.sims {
        let dependency = DependencyRef::required(
            DependencyKind::RealizationRevision,
            DependencyTarget::realization_revision(&sim.realization),
        );
        if !edges.contains(&dependency) {
            edges.push(dependency);
        }
        if let Some(weights) = &sim.weights {
            edges.push(DependencyRef::required(
                DependencyKind::FamilyVersion,
                DependencyTarget::family_version(&sim.family_version),
            ));
            for entry in weights
                .basis
                .by_encoding
                .values()
                .flat_map(|cells| cells.values())
            {
                if let looklab_schema::WeightEvidence::OwnReport(id) = entry.evidence {
                    edges.push(DependencyRef::required(
                        DependencyKind::Report,
                        DependencyTarget::report(&id),
                    ));
                }
            }
        }
    }
    edges.sort();
    edges.dedup();
    insert_dependency_edges(conn, "bundle_revision", &id.to_hex(), &edges, now).await?;
    for sim in &revision.sims {
        sqlx::query(
            "INSERT INTO model_bundle_revision_realizations (bundle_id, realization_id)
             VALUES (?, ?)
             ON CONFLICT DO NOTHING",
        )
        .bind(id.to_hex())
        .bind(sim.realization.as_str())
        .execute(&mut *conn)
        .await?;
    }
    if inserted > 0 {
        bump_publication(conn).await?;
    }
    Ok(id)
}

pub async fn bundle_revision(
    conn: &mut SqliteConnection,
    id: &MatchBundleRevisionId,
) -> Result<Option<StoredBundleRevision>> {
    let row = sqlx::query("SELECT manifest, created_at FROM model_bundle_revisions WHERE id = ?")
        .bind(id.to_hex())
        .fetch_optional(&mut *conn)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let manifest: String = row.try_get("manifest")?;
    let created_at: i64 = row.try_get("created_at")?;
    let revision = MatchBundleRevision::parse_manifest(&manifest, created_at)?;
    if revision.id != *id {
        return Err(StoreError::InvalidInput(
            "bundle manifest bytes do not hash to their id".to_owned(),
        ));
    }
    Ok(Some(StoredBundleRevision {
        id: *id,
        revision,
        manifest,
        artifacts: public_artifacts(conn, "bundle_revision", &id.to_hex()).await?,
        dependencies: dependencies(conn, "bundle_revision", &id.to_hex()).await?,
    }))
}

pub async fn bundle_revisions(conn: &mut SqliteConnection) -> Result<Vec<StoredBundleRevision>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM model_bundle_revisions ORDER BY body, epoch, created_at",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut revisions = Vec::new();
    for id in ids {
        let id = MatchBundleRevisionId::parse(&id)
            .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
        if let Some(revision) = bundle_revision(conn, &id).await? {
            revisions.push(revision);
        }
    }
    Ok(revisions)
}

pub async fn current_bundles(conn: &mut SqliteConnection) -> Result<Vec<CurrentBundle>> {
    let rows = sqlx::query(
        "SELECT body, epoch, \"use\", bundle_id, applicability, invalidated_reason
         FROM model_effective_bundles ORDER BY body, epoch, \"use\"",
    )
    .fetch_all(&mut *conn)
    .await?;
    rows.iter()
        .map(|row| {
            let epoch: i64 = row.try_get("epoch")?;
            Ok(CurrentBundle {
                body: body_id(&row.try_get::<String, _>("body")?)?,
                epoch: u32::try_from(epoch).unwrap_or(0),
                use_: ProjectionUse::parse(row.try_get::<String, _>("use")?.as_str())?,
                bundle: MatchBundleRevisionId::parse(&row.try_get::<String, _>("bundle_id")?)
                    .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                applicability: projection_applicability(row)?,
            })
        })
        .collect()
}

pub async fn current_bundle_sims(conn: &mut SqliteConnection) -> Result<Vec<CurrentBundleSim>> {
    let rows = sqlx::query(
        "SELECT subject_key, \"use\", bundle_id, report_id, body, epoch
         FROM model_effective_bundle_sims
         ORDER BY subject_key, selection_generation DESC, \"use\"",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut selections = Vec::with_capacity(rows.len());
    for row in rows {
        let bundle = MatchBundleRevisionId::parse(row.try_get::<&str, _>("bundle_id")?)
            .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
        let report = row
            .try_get::<Option<&str>, _>("report_id")?
            .map(report_id)
            .transpose()?;
        if let Some(report) = report
            && !report_applicable(conn, &report).await?
        {
            continue;
        }
        let subject: ModelSubject = parse_subject(row.try_get("subject_key")?)?;
        selections.push(CurrentBundleSim {
            subject: subject.key(),
            selection: CurrentBundle {
                body: body_id(row.try_get("body")?)?,
                epoch: u32::try_from(row.try_get::<i64, _>("epoch")?).unwrap_or(0),
                use_: ProjectionUse::parse(row.try_get("use")?)?,
                bundle,
                applicability: Applicability::Current,
            },
            report,
        });
    }
    Ok(selections)
}

pub async fn select_bundle(
    conn: &mut SqliteConnection,
    request: &BundleSelection<'_>,
    now: i64,
) -> Result<BundleSelectionOutcome> {
    if !lease_valid(conn, request.lease).await? {
        return Ok(BundleSelectionOutcome::Rejected(
            BundleSelectionRejection::LeaseLost,
        ));
    }
    if !sources_current(conn, request.sources).await? {
        return Ok(BundleSelectionOutcome::Rejected(
            BundleSelectionRejection::SupersededSources,
        ));
    }
    if !matches!(
        request.use_,
        ProjectionUse::QualifiedMatch | ProjectionUse::ExperimentalMatch
    ) {
        return Ok(BundleSelectionOutcome::Rejected(
            BundleSelectionRejection::UseNotSelectable(request.use_),
        ));
    }
    let Some(stored) = bundle_revision(conn, request.id).await? else {
        return Ok(BundleSelectionOutcome::Rejected(
            BundleSelectionRejection::UnknownBundle(*request.id),
        ));
    };
    if bundle_invalidated(conn, request.id).await? {
        return Ok(BundleSelectionOutcome::Rejected(
            BundleSelectionRejection::Invalidated(*request.id),
        ));
    }
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM model_bundle_revision_realizations binding
         JOIN model_superseded_realization_estimators superseded ON superseded.id = binding.realization_id
         WHERE binding.bundle_id = ?)",
    )
    .bind(request.id.to_hex())
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(BundleSelectionOutcome::Rejected(BundleSelectionRejection::SupersededEstimator));
    }
    if stored.revision.body != *request.body {
        return Ok(BundleSelectionOutcome::Rejected(
            BundleSelectionRejection::BodyMismatch {
                expected: request.body.clone(),
                actual: stored.revision.body,
            },
        ));
    }
    if stored.revision.epoch.get() != request.epoch {
        return Ok(BundleSelectionOutcome::Rejected(
            BundleSelectionRejection::EpochMismatch {
                expected: request.epoch,
                actual: stored.revision.epoch.get(),
            },
        ));
    }
    let mut pins = BTreeSet::new();
    pins.extend(
        body_state_calibration(
            conn,
            &stored.revision.body,
            stored.revision.body_state_version,
        )
        .await?,
    );
    for sim in &stored.revision.sims {
        pins.extend(family_calibration_pin(conn, &sim.family_version).await?);
    }
    if request.use_ == ProjectionUse::QualifiedMatch {
        for sim in &stored.revision.sims {
            let report: Option<String> = sqlx::query_scalar(
                "SELECT selected_report_id FROM model_effective_projections
                 WHERE \"use\" = 'qualified_match' AND capability = 'controls_matching'
                   AND selected_candidate_id = ? AND applicability = 'current'
                   AND selected_report_id IS NOT NULL
                 ORDER BY updated_at DESC, selected_report_id LIMIT 1",
            )
            .bind(sim.realization.as_str())
            .fetch_optional(&mut *conn)
            .await?;
            let applicable = match report {
                Some(report) => report_applicable(conn, &report_id(&report)?).await?,
                None => false,
            };
            if !applicable {
                return Ok(BundleSelectionOutcome::Rejected(
                    BundleSelectionRejection::MissingQualification(sim.realization.clone()),
                ));
            }
        }
    }
    for pin in pins {
        if !calibration_allows_new_selection(conn, pin, request.use_).await? {
            return Ok(BundleSelectionOutcome::Rejected(
                BundleSelectionRejection::Invalidated(*request.id),
            ));
        }
    }
    if let Some(rejection) = verify_owner_snapshot(
        conn,
        "bundle_revision",
        &request.id.to_hex(),
        request.snapshot,
    )
    .await?
    {
        return Ok(BundleSelectionOutcome::Rejected(match rejection {
            SelectionRejection::DependencyAdvanced(dependency) => {
                BundleSelectionRejection::DependencyAdvanced(dependency)
            }
            SelectionRejection::DependencyUnregistered(dependency) => {
                BundleSelectionRejection::DependencyUnregistered(dependency)
            }
            SelectionRejection::RevokedDependency(dependency) => {
                BundleSelectionRejection::RevokedDependency(dependency)
            }
            _ => unreachable!("owner snapshot checks only dependency rejections"),
        }));
    }
    let current: Option<String> = sqlx::query_scalar(
        "SELECT bundle_id FROM model_bundle_current
         WHERE body = ? AND epoch = ? AND \"use\" = ?",
    )
    .bind(request.body.as_str())
    .bind(i64::from(request.epoch))
    .bind(request.use_.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let candidate_id = request.id.to_hex();
    if request.expected == Some(request.id)
        && current.as_deref() == Some(candidate_id.as_str())
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM model_effective_bundles
             WHERE body = ?1 AND epoch = ?2 AND \"use\" = ?3 AND bundle_id = ?4 AND applicability = 'current')
             AND NOT EXISTS (
               SELECT 1 FROM model_bundle_head_sims h
               LEFT JOIN model_bundle_sim_current s ON s.subject_key = h.subject_key AND s.\"use\" = h.\"use\"
               WHERE h.body = ?1 AND h.epoch = ?2 AND h.\"use\" = ?3 AND h.bundle_id = ?4
                 AND (s.bundle_id IS NOT h.bundle_id OR s.report_id IS NOT h.report_id))",
        )
        .bind(request.body.as_str())
        .bind(i64::from(request.epoch))
        .bind(request.use_.as_str())
        .bind(&candidate_id)
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(BundleSelectionOutcome::Selected);
    }
    let selected = match (current.as_deref(), request.expected) {
        (None, None) => {
            let inserted = sqlx::query(
                "INSERT INTO model_bundle_current
                 (body, epoch, \"use\", bundle_id, applicability, invalidated_reason, updated_at)
                 VALUES (?, ?, ?, ?, 'current', NULL, ?)
                 ON CONFLICT DO NOTHING",
            )
            .bind(request.body.as_str())
            .bind(i64::from(request.epoch))
            .bind(request.use_.as_str())
            .bind(request.id.to_hex())
            .bind(now)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            inserted == 1
        }
        (Some(current), Some(expected)) if current == expected.to_hex() => {
            let updated = sqlx::query(
                "UPDATE model_bundle_current
                 SET bundle_id = ?, applicability = 'current', invalidated_reason = NULL,
                     updated_at = ?
                 WHERE body = ? AND epoch = ? AND \"use\" = ? AND bundle_id IS ?",
            )
            .bind(request.id.to_hex())
            .bind(now)
            .bind(request.body.as_str())
            .bind(i64::from(request.epoch))
            .bind(request.use_.as_str())
            .bind(current)
            .execute(&mut *conn)
            .await?
            .rows_affected();
            updated == 1
        }
        _ => false,
    };
    if selected {
        bump_publication(conn).await?;
        return Ok(BundleSelectionOutcome::Selected);
    }
    let actual = current
        .map(|value| MatchBundleRevisionId::parse(&value))
        .transpose()
        .map_err(|error| StoreError::InvalidInput(error.to_string()))?;
    Ok(BundleSelectionOutcome::Stale { actual })
}

pub async fn record_evidence_request(
    conn: &mut SqliteConnection,
    report: &ModelReportId,
    subject: &SubjectKey,
    capability: QualificationCapability,
    request: &EvidenceRequest,
    now: i64,
) -> Result<()> {
    let inserted = sqlx::query(
        "INSERT INTO model_evidence_bounties
         (report_id, subject_key, capability, request_kind, detail, created_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT DO NOTHING",
    )
    .bind(report.to_hex())
    .bind(subject.as_str())
    .bind(capability.as_str())
    .bind(request.kind.as_str())
    .bind(&request.detail)
    .bind(now)
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if inserted > 0 {
        bump_publication(conn).await?;
    }
    Ok(())
}

pub async fn record_active_evidence_request(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    capability: QualificationCapability,
    request: &EvidenceRequest,
    observed_groups: Option<u32>,
    now: i64,
) -> Result<()> {
    let exists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_subjects WHERE key = ?")
        .bind(subject.as_str())
        .fetch_one(&mut *conn)
        .await?;
    if exists == 0 {
        return Err(StoreError::UnknownSubject(subject.clone()));
    }
    let observed = observed_groups.map(i64::from);
    let previous: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT detail, observed_groups FROM model_active_evidence_requests
         WHERE subject_key = ? AND capability = ? AND request_kind = ?",
    )
    .bind(subject.as_str())
    .bind(capability.as_str())
    .bind(request.kind.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let changed = previous.as_ref() != Some(&(request.detail.clone(), observed));
    sqlx::query(
        "INSERT INTO model_active_evidence_requests
         (subject_key, capability, request_kind, detail, observed_groups, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (subject_key, capability, request_kind) DO UPDATE
         SET detail = excluded.detail, observed_groups = excluded.observed_groups,
             updated_at = excluded.updated_at",
    )
    .bind(subject.as_str())
    .bind(capability.as_str())
    .bind(request.kind.as_str())
    .bind(&request.detail)
    .bind(observed)
    .bind(now)
    .bind(now)
    .execute(&mut *conn)
    .await?;
    if changed {
        bump_publication(conn).await?;
    }
    Ok(())
}

pub async fn resolve_active_evidence_request(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    kind: EvidenceRequestKind,
) -> Result<bool> {
    let deleted = sqlx::query(
        "DELETE FROM model_active_evidence_requests
         WHERE subject_key = ? AND request_kind = ?",
    )
    .bind(subject.as_str())
    .bind(kind.as_str())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    if deleted > 0 {
        bump_publication(conn).await?;
    }
    Ok(deleted > 0)
}

pub async fn evidence_requests(conn: &mut SqliteConnection) -> Result<Vec<StoredEvidenceRequest>> {
    let report_rows = sqlx::query(
        "SELECT report_id, subject_key, capability, request_kind, detail, created_at
         FROM model_evidence_bounties ORDER BY created_at, report_id, request_kind",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut requests: Vec<StoredEvidenceRequest> = Vec::new();
    for row in &report_rows {
        let report = report_id(&row.try_get::<String, _>("report_id")?)?;
        if !report_applicable(conn, &report).await? {
            continue;
        }
        let (subject_key, subject) = stored_subject(&row.try_get::<String, _>("subject_key")?)?;
        requests.push(StoredEvidenceRequest {
            origin: EvidenceRequestOrigin::Report(report),
            subject,
            subject_key,
            capability: QualificationCapability::parse(
                row.try_get::<String, _>("capability")?.as_str(),
            )?,
            request: EvidenceRequest {
                kind: EvidenceRequestKind::parse(
                    row.try_get::<String, _>("request_kind")?.as_str(),
                )?,
                detail: row.try_get("detail")?,
            },
            observed_groups: None,
            created_at: row.try_get("created_at")?,
        });
    }
    let active_rows = sqlx::query(
        "SELECT subject_key, capability, request_kind, detail, observed_groups, created_at
         FROM model_active_evidence_requests ORDER BY created_at, subject_key, request_kind",
    )
    .fetch_all(&mut *conn)
    .await?;
    requests.extend(
        active_rows
            .iter()
            .map(|row| {
                let (subject_key, subject) =
                    stored_subject(&row.try_get::<String, _>("subject_key")?)?;
                Ok(StoredEvidenceRequest {
                    origin: EvidenceRequestOrigin::PreCandidate,
                    subject,
                    subject_key,
                    capability: QualificationCapability::parse(
                        row.try_get::<String, _>("capability")?.as_str(),
                    )?,
                    request: EvidenceRequest {
                        kind: EvidenceRequestKind::parse(
                            row.try_get::<String, _>("request_kind")?.as_str(),
                        )?,
                        detail: row.try_get("detail")?,
                    },
                    observed_groups: row
                        .try_get::<Option<i64>, _>("observed_groups")?
                        .and_then(|groups| u32::try_from(groups).ok()),
                    created_at: row.try_get("created_at")?,
                })
            })
            .collect::<Result<Vec<_>>>()?,
    );
    requests.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.subject_key.as_str().cmp(right.subject_key.as_str()))
            .then_with(|| left.request.kind.as_str().cmp(right.request.kind.as_str()))
    });
    Ok(requests)
}

pub async fn prune_evidence_requests(
    conn: &mut SqliteConnection,
    report: &ModelReportId,
) -> Result<()> {
    let deleted = sqlx::query("DELETE FROM model_evidence_bounties WHERE report_id = ?")
        .bind(report.to_hex())
        .execute(&mut *conn)
        .await?
        .rows_affected();
    if deleted > 0 {
        bump_publication(conn).await?;
    }
    Ok(())
}
