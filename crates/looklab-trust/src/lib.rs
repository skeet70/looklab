// SPDX-License-Identifier: AGPL-3.0-or-later
//! Contribution weights, tiers, reputation, caps, release gates and rollback planning.
//!
//! Pure computation over typed inputs; the server and worker map database rows into
//! these types and persist the audit events operations return.

pub mod bounty;
pub mod error;
pub mod evidence;
pub mod gates;
#[cfg(feature = "harness")]
pub mod harness;
pub mod ids;
pub mod params;
pub mod region;
pub mod reputation;
pub mod rollback;
pub mod root;
mod root_context;
pub mod standing;
pub mod state;
pub mod weight;

pub use bounty::{
    Attribution, AttributionEvidence, AttributionResponse, Bounty, BountyReason, BountyStatus,
    BountyTarget, BountyVerification, ColourCondition, ConditionWeight, ConditionalCellMoment,
    DeclaredCondition, EpochOrdinal, JointResidualCovariance, ModelVersions, REACHABILITY_DELTA_E,
    Reachability, ReachabilityClaim, ReachabilityPoint, ReachabilityWitness, RecipeKey,
    RecipeLeaderboard, RecipePrediction, RecipeScore, RecipeScoreStatus, RecipeSource,
    RegionConditionScope, RegionResidual, RegionUncertainty, RegionalSigma, ResidualObservation,
    UnassessedRecipeReason, VerifiedRecipe, analyze_conditional_cells, analyze_residuals,
    leaderboards, parse_scoring_metric, rank_bounties, reachability_from_witness,
    region_uncertainties, resolution_status, resolve_bounty, score_recipe, scoring_metric_name,
    unreachable_from_bound,
};
pub use error::{Result, TrustError};
pub use evidence::{EvidenceGrid, coverage_gain, evidence};
pub use gates::{
    BoundRootCase, BoundRootComparisons, DriftGateReport, GateInput, GateKind, GateReference,
    GateReport, GatedProbe, GatedUnion, IDENTIFIED_CLIP_DERIVATIVE, ProbeEstimate, ProbeSupport,
    ROOT_CONTEXT_METHOD, RootCasePrediction, RootComparisonStatus, RootContextReport,
    RootGateReport, RootMissingAdmission, RootObservation, VersionProbes, VersionRole, Violation,
    convert_exposure_gauge, exposure_gauge_excluded, gate_reanchor, gate_reanchor_bound,
    gate_release, gate_release_bound,
};
pub use ids::{
    ArtifactHash, ContributionId, CredentialId, EffectiveContributorId, ImageRef, SerialLink,
    SerialReuse, VersionId, resolve_effective_contributors, serial_reuse,
};
pub use looklab_model::{OutputContext, OutputPin};
pub use looklab_schema::{AssessmentStatus, ScoringMetric};
pub use params::TrustParams;
pub use region::{
    EXPOSURE_CELLS, EXPOSURE_MAX, EXPOSURE_MIN, HUE_CELLS, NEUTRAL_CHROMA, Region, RegionCoverage,
    SceneCell,
};
pub use reputation::{
    REPUTATION_MAX, REPUTATION_MIN, REPUTATION_NEUTRAL, Reputation, ReputationUpdate,
};
pub use rollback::{LookVersionRecord, RevertPlan, VersionStatus, plan_revert};
pub use root::{
    EndorsedContributor, RootAdmission, RootDataKind, RootSession, RootTarget, admission_eligible,
    rooted, sunset_ready, sunset_sessions,
};
pub use standing::{Scope, ScopeRule, Standing, Tier};
pub use state::{
    Actor, AuditEvent, CredentialState, Endorsement, EvidenceRef, Grant, ModerationOutcome,
    ProposalId, Role, TrustState,
};
pub use weight::{
    BodyImageWeight, BodyWeightInput, BodyWeightReport, CapReason, CapReduction, CapReport,
    CaptureTuple, ImageWeight, LookWeightInput, LookWeightReport, RegionWeights, StagePartition,
    WeightImage, body_contributor_cap, look_contributor_cap, partition_stages, weight_body,
    weight_look,
};
