// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_color::RgbSpace;
use looklab_model::ProbeId;
use looklab_publish::{GateCheck, GateCheckOutcome, GateSummary, ProvenanceSummary};
use looklab_trust::{
    GateKind, GateReport, GatedUnion, ProbeSupport, RootComparisonStatus, RootGateReport,
};
use looklab_upload::{BodyId, LookSlug};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::config::WorkerConfig;
use crate::error::Result;
use crate::jobs::JobOwnership;

pub const LOOK_ARTIFACT: &str = "look.looklab";
pub const CRM_ARTIFACT: &str = "crm.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredProbe {
    pub id: ProbeId,
    #[serde(default)]
    pub uncertainty_method: looklab_model::file::ProbeUncertaintyMethod,
    #[serde(default)]
    pub calibration_covariance: looklab_model::file::CalibrationCovarianceState,
    #[serde(default)]
    pub fit_covariance: looklab_model::file::FitCovarianceState,
    #[serde(default)]
    pub band_factor: looklab_model::file::BandFactor,
    #[serde(default)]
    pub sampling_covariance: looklab_model::file::ProbeSamplingCovariance,
    #[serde(default)]
    pub post_covariance_state: looklab_model::file::PostCovarianceState,
    /// Pre-clip `σ_ΔE`.
    pub sigma: f64,
    /// Post-clip `σ_ΔE`.
    #[serde(default)]
    pub sigma_post: f64,
    /// `|b_p|`, ΔE.
    #[serde(default)]
    pub bias_de: f64,
    /// The pre-clip value was identified in the fit that published this version.
    #[serde(default)]
    pub pre_clip_identified: bool,
    /// The support causes as the fit decided them.
    #[serde(default)]
    pub support: ProbeSupport,
}

/// The frame of [`ReleaseRecord::gauge`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GaugeConvention {
    /// `median(x_i - exposure_hint_ev)`; no exact relative conversion exists.
    #[default]
    LegacyAbsoluteHeader,
    /// `median(x_i)`.
    Relative,
}

/// Held-out model-error refit outcome behind a fit's probe support.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeldOutRefit {
    /// No held-out refit was recorded as unconverged, including records that predate this field.
    #[default]
    Unflagged,
    /// K-fold model-error support holds the calibration pin fixed.
    Conditional,
    /// A held-out refit did not converge; every probe publishes without held-out evidence.
    NotConverged,
}

impl HeldOutRefit {
    pub fn of(evidence: looklab_fit::HeldOutEvidence) -> Self {
        match evidence {
            looklab_fit::HeldOutEvidence::RefitNotConverged => Self::NotConverged,
            looklab_fit::HeldOutEvidence::AppliedConditional => Self::Conditional,
            looklab_fit::HeldOutEvidence::Applied | looklab_fit::HeldOutEvidence::Unavailable => {
                Self::Unflagged
            }
        }
    }

    pub fn is_unflagged(&self) -> bool {
        *self == Self::Unflagged
    }
}

/// The gauge designation a release was fitted under ([docs/02 §2.1]).
///
/// [docs/02 §2.1]: ../../../docs/02-color-pipeline.md
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeDesignationUse {
    pub designation: looklab_server::admin::GaugeDesignationId,
    /// Present on a family's first release under `designation` that has a previous release:
    /// that release re-anchors the family and passed the re-anchor gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reanchor: Option<GaugeReanchor>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GaugeReanchor {
    pub reference: looklab_server::admin::GaugeReference,
    /// The previous release's reference, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_reference: Option<looklab_server::admin::GaugeReference>,
    pub previous_version: u32,
    /// `L'(XYZ) = L(2^Δξ · XYZ)` puts the previous Look in the new exposure gauge.
    pub delta_xi: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseRecord {
    pub version: u32,
    pub gauge: f64,
    /// Records without a frame are legacy.
    #[serde(default)]
    pub gauge_convention: GaugeConvention,
    pub anchor: u32,
    /// Nominal canonical rendering clip.
    #[serde(default)]
    pub clip_k: f64,
    /// Output encoding of the published probe predictions.
    #[serde(default = "default_output_space")]
    pub output_space: RgbSpace,
    pub probes: Vec<StoredProbe>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_origin_sd: Option<looklab_model::file::ExposureOriginSd>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_origin_set: Option<looklab_model::file::ExposureOriginSetId>,
    /// Probes supported in any version published since [`Self::anchor`].
    #[serde(default)]
    pub gated_since_anchor: GatedUnion,
    /// The fit reached its stationarity certificate; a diagnostic on a legacy fitted LUT record,
    /// which carries [`Self::approximation_p95`]. False on a [`ReleaseTarget::LutComposition`] record.
    #[serde(default)]
    pub converged: bool,
    /// Absent for a first candidate, which has no previous or anchor to drift against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate: Option<GateReport>,
    /// Supported-probe p95 ΔE of a legacy fitted LUT record, its acceptance gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approximation_p95: Option<f64>,
    #[serde(default, skip_serializing_if = "ReleaseTarget::is_fitted")]
    pub target: ReleaseTarget,
    #[serde(default, skip_serializing_if = "HeldOutRefit::is_unflagged")]
    pub held_out_refit: HeldOutRefit,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_measurements: Option<looklab_fit::hierarchical::HoldoutMeasurements>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gauge_designation: Option<GaugeDesignationUse>,
    pub provenance: ProvenanceSummary,
    pub created_at: i64,
}

fn default_output_space() -> RgbSpace {
    RgbSpace::Srgb
}

/// What a release's look document evaluates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseTarget {
    /// Fitted layers; every record written before LUT compositions.
    #[default]
    Fitted,
    /// The imported LUT composition itself.
    LutComposition,
}

impl ReleaseTarget {
    fn is_fitted(&self) -> bool {
        *self == Self::Fitted
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefitOutcome {
    Published(u32),
    Held(u32),
    /// A reference release predates the relative exposure gauge; nothing was published.
    MigrationRequired(u32),
    /// The native fit exhausted its budget; nothing was published.
    NotConverged(u32),
    NotFitted(looklab_schema::NotFittedReason),
    /// The body has no input transform, so its photos cannot enter a colour fit yet.
    Unavailable(String),
    Skipped,
}

pub async fn run(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    bodies: &[BodyId],
    ownership: &JobOwnership,
) -> Result<Vec<(BodyId, LookSlug, RefitOutcome)>> {
    crate::model_fit::run(db_pool, config, bodies, ownership).await
}

pub async fn run_forced(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
) -> Result<Vec<(BodyId, LookSlug, RefitOutcome)>> {
    crate::model_fit::run_forced(db_pool, config, ownership).await
}

fn root_gate_check(name: &str, root: &RootGateReport) -> GateCheck {
    let (outcome, detail) = match root.context.as_ref().map(|context| context.status) {
        Some(RootComparisonStatus::NoAdmittedRoots) => (
            Some(GateCheckOutcome::NotApplicable),
            Some("No admitted reference roots".to_owned()),
        ),
        Some(RootComparisonStatus::NoReference) => (
            Some(GateCheckOutcome::NotApplicable),
            Some("No reference version".to_owned()),
        ),
        Some(RootComparisonStatus::Insufficient) => (
            Some(GateCheckOutcome::Insufficient),
            Some("Required bound reference context is incomplete".to_owned()),
        ),
        Some(RootComparisonStatus::Pass) => (Some(GateCheckOutcome::Passed), None),
        Some(RootComparisonStatus::Fail) => (Some(GateCheckOutcome::Failed), None),
        None => (None, None),
    };
    GateCheck {
        name: name.to_owned(),
        passed: root.pass,
        outcome,
        detail,
    }
}

pub fn gate_summary(release: &ReleaseRecord) -> GateSummary {
    let mut checks = Vec::with_capacity(6);
    if let Some(report) = release.gate.as_ref() {
        let drift = [
            ("drift_previous", report.drift_previous.pass),
            ("drift_anchor", report.drift_anchor.pass),
        ];
        let gated_drift = match report.kind {
            GateKind::Release => &drift[..],
            GateKind::ReAnchor => &[],
        };
        checks.push(root_gate_check("root_previous", &report.root_previous));
        checks.push(root_gate_check("root_anchor", &report.root_anchor));
        for (name, passed) in gated_drift
            .iter()
            .copied()
            .chain([("supported_regions", report.supported_regressions.is_empty())])
        {
            checks.push(GateCheck {
                name: name.to_owned(),
                passed,
                outcome: None,
                detail: None,
            });
        }
    }
    match (release.target, release.approximation_p95) {
        (ReleaseTarget::LutComposition, _) => checks.push(GateCheck {
            name: "composition".to_owned(),
            passed: true,
            outcome: None,
            detail: Some("the LUT composition is the target; nothing is approximated".to_owned()),
        }),
        (ReleaseTarget::Fitted, Some(p95)) => checks.push(GateCheck {
            name: "approximation".to_owned(),
            passed: p95.is_finite() && p95 <= 1.0,
            outcome: None,
            detail: Some(if release.converged {
                format!("p95 {p95:.3} ΔE")
            } else {
                format!("p95 {p95:.3} ΔE; the fit did not reach its stationarity certificate")
            }),
        }),
        (ReleaseTarget::Fitted, None) => checks.push(GateCheck {
            name: "converged".to_owned(),
            passed: release.converged,
            outcome: None,
            detail: (!release.converged)
                .then(|| "the native stage exhausted its sweep budget".to_owned()),
        }),
    }
    GateSummary { checks }
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_model::file::ProbeUncertaintyMethod;

    #[test]
    fn root_manifest_distinguishes_absence_from_a_hold() {
        use looklab_trust::{
            BoundRootComparisons, GateInput, RootMissingAdmission, TrustParams, gate_release_bound,
        };
        let mut inventory = BoundRootComparisons {
            inventory_revision: 1,
            inventory_digest: "empty".to_owned(),
            required_admission_ids: Vec::new(),
            cases: Vec::new(),
            missing: Vec::new(),
            previous_required: true,
            anchor_required: true,
        };
        let params = TrustParams::default();
        let inputs = GateInput::default();
        let report = gate_release_bound(&params, &inputs, &inventory);
        let check = root_gate_check("root_previous", &report.root_previous);
        assert_eq!(check.outcome, Some(GateCheckOutcome::NotApplicable));
        assert!(check.passed);
        assert_eq!(
            serde_json::to_value(check).unwrap()["outcome"],
            "not_applicable"
        );
        inventory.required_admission_ids.push("root".to_owned());
        inventory.missing.push(RootMissingAdmission {
            admission_id: "root".to_owned(),
            reason: "missing context".to_owned(),
        });
        let report = gate_release_bound(&params, &inputs, &inventory);
        let check = root_gate_check("root_previous", &report.root_previous);
        assert_eq!(check.outcome, Some(GateCheckOutcome::Insufficient));
        assert!(!check.passed);
    }

    #[test]
    fn legacy_stored_probe_keeps_its_estimate() {
        let probe: StoredProbe =
            serde_json::from_str(r#"{"id":"p0","sigma":1.1,"sigma_post":1.2}"#).unwrap();
        assert_eq!(
            probe.uncertainty_method,
            ProbeUncertaintyMethod::ConditionalRidge
        );
        assert_eq!(probe.sigma, 1.1);
        assert_eq!(probe.sigma_post, 1.2);
    }
}
