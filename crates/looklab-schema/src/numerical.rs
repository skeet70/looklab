// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::{BodyId, LookId};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NumericalBlock {
    Body(BodyId),
    Family(LookId),
    Joint,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct NumericalFailure {
    pub block: NumericalBlock,
    pub report: StationarityReport,
    /// The terminal joint sweep stalled without evaluating an objective trial.
    #[serde(default)]
    pub no_proposal: Option<JointNoProposal>,
}

/// The observed branch where a joint sweep stopped without evaluating a trial.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoProposalReason {
    DimensionMismatch,
    InvalidDiagonal,
    ZeroGradientUncertified,
    FactorizationUnavailable,
    PreconditionerFailed,
    RadiusUnavailable,
    NoEligibleCandidate,
    RadiusExhausted,
    AttemptLimit,
}

impl NoProposalReason {
    pub fn label(self) -> &'static str {
        match self {
            Self::DimensionMismatch => "joint coordinate dimensions did not match",
            Self::InvalidDiagonal => "joint model diagonal was not finite and positive",
            Self::ZeroGradientUncertified => "zero gradient without a stationary certificate",
            Self::FactorizationUnavailable => "joint factorization was unavailable",
            Self::PreconditionerFailed => "coupled preconditioning failed",
            Self::RadiusUnavailable => "trust radius was unavailable",
            Self::NoEligibleCandidate => "neither step model supplied an eligible candidate",
            Self::RadiusExhausted => "neither trust radius could shrink further",
            Self::AttemptLimit => "joint attempt limit was reached",
        }
    }
}

/// No objective trial was evaluated in this terminal stalled joint sweep.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct JointNoProposal {
    pub component: usize,
    pub sweep: usize,
    pub reason: NoProposalReason,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct NumericalEvidence {
    pub id: crate::ContributionRef,
    pub body: BodyId,
    pub uploaded_at: i64,
}

/// A non-negative energy in nats of the tempered fit objective.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd, serde::Serialize)]
pub struct Nats(f64);

impl Nats {
    pub const ZERO: Self = Self(0.0);

    /// Returns `None` for a negative or non-finite value.
    pub fn checked(value: f64) -> Option<Self> {
        (value.is_finite() && value >= 0.0).then_some(Self(value))
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

impl<'de> serde::Deserialize<'de> for Nats {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = <f64 as serde::Deserialize>::deserialize(deserializer)?;
        Self::checked(value)
            .ok_or_else(|| serde::de::Error::custom("expected finite nonnegative nats"))
    }
}

/// Where in the fit the reported certificate was computed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CertificateOrigin {
    /// The final refinement stage certified its own linearization state.
    FinalStage,
    /// The returned native endpoint was recertified.
    PostFitRecertification,
    /// The recipe objective was certified with the native Look and exposure modes pinned.
    RecipeStage,
}

/// Why a stationarity certificate could not resolve.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum CertificateTermination {
    /// The linear solve hit its iteration or stall limit.
    WorkLimit,
    /// The positive model lost curvature.
    NonpositiveCurvature,
    /// A nuisance, border or preconditioner factorization failed.
    Factorization,
    /// Non-finite arithmetic in the model or solve.
    Nonfinite,
    /// A free coordinate has no strictly positive prior floor.
    NoPriorFloor,
    /// The conditional sigma root is not bracketed or not finite.
    SigmaUnbracketed,
    /// A residual coordinate outside the free mask is nonzero.
    PinViolation,
    /// The resolved bounds straddled the stationarity threshold.
    BoundNotDecisive,
    /// The refreshed objective left the evaluator's domain or was not finite.
    InvalidObjective,
    /// Recipe refinement requires a certified native endpoint.
    NativeEndpointUncertified,
}

impl CertificateTermination {
    pub fn label(self) -> &'static str {
        match self {
            Self::WorkLimit => "work-limit",
            Self::NonpositiveCurvature => "nonpositive-curvature",
            Self::Factorization => "factorization",
            Self::Nonfinite => "nonfinite",
            Self::NoPriorFloor => "no-floor",
            Self::SigmaUnbracketed => "sigma-unbracketed",
            Self::PinViolation => "pin-violation",
            Self::BoundNotDecisive => "bound-not-decisive",
            Self::InvalidObjective => "invalid-objective",
            Self::NativeEndpointUncertified => "native-endpoint-uncertified",
        }
    }
}

/// First-order, model-scaled stationarity of the free coordinates.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum StationarityCertificate {
    /// The certified upper bound on the stationarity energy is at or below 1e-3 nats.
    CertifiedStationary { upper: Nats },
    /// A valid lower bound on the stationarity energy exceeds 1e-3 nats.
    CertifiedNonstationary { lower: Nats },
    /// Neither conclusion was established.
    Unresolved { termination: CertificateTermination },
}

impl StationarityCertificate {
    pub fn is_certified_stationary(self) -> bool {
        matches!(self, Self::CertifiedStationary { .. })
    }
}

/// Work and explicit residual of a certificate solve.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CertificateWork {
    pub iterations: usize,
    /// Explicit relative residual of the complete undamped system after back-substitution.
    pub relative_residual: Option<f64>,
    pub dim: usize,
    pub residual_coordinates: usize,
}

/// Certified interval on the stationarity energy, retained even when it is not decisive.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StationarityBounds {
    pub lower: Nats,
    pub upper: Nats,
}

/// Stationarity certification at a native or recipe endpoint.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StationarityReport {
    pub origin: CertificateOrigin,
    pub certificate: StationarityCertificate,
    pub work: Option<CertificateWork>,
    /// The interval the certificate was decided from, when both bounds were computed.
    pub bounds: Option<StationarityBounds>,
}
