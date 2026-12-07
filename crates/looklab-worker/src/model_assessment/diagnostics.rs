// SPDX-License-Identifier: AGPL-3.0-or-later
//! Independent camera-local diagnostic predictions consumed by P1.9.

use std::collections::{BTreeMap, BTreeSet};

use looklab_color::ucs::{Ucs, delta_e_ucs};
use looklab_model::ProbeId;
use looklab_schema::CrossBodyAgreementUnassessed;
use looklab_schema::{BodyRealizationId, FamilyTargetId, Sha256Hex, SourceRef, SubjectKey};
use looklab_server::model_store::{self, EvidenceGroupId, StoredRealizationRevision};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::config::WorkerConfig;
use crate::refit::HeldOutRefit;

pub(crate) const DIAGNOSTIC_FORMAT: &str = "looklab-camera-local-diagnostics/1";

/// Identity of the diagnostic fitting procedure; a change that can move its
/// result changes this value and reruns stored diagnostics.
pub(crate) const DIAGNOSTIC_FIT_FORMAT: &str = "looklab-camera-local-fit/1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct CameraLocalDiagnostics {
    pub format: String,
    pub subject: BodyRealizationId,
    pub target: FamilyTargetId,
    pub realization: SubjectKey,
    pub realization_version: u32,
    pub source: DiagnosticSource,
    pub input_transform: Sha256Hex,
    pub realization_params: Sha256Hex,
    pub gauge: Sha256Hex,
    pub control_response: Sha256Hex,
    pub groups: Vec<EvidenceGroupId>,
    pub probes: Vec<DiagnosticProbe>,
    pub budget: DiagnosticBudget,
    /// Input identity of the fit that produced this record; absent on older rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "HeldOutRefit::is_unflagged")]
    pub held_out_refit: HeldOutRefit,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DiagnosticSource {
    pub fitter: SourceRef,
    pub evaluator: SourceRef,
    pub model: SourceRef,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DiagnosticProbe {
    pub probe: ProbeId,
    pub post_clip: [f64; 3],
    pub supported: bool,
    pub sigma_de: f64,
}

pub(crate) type ReferenceProbes = BTreeMap<ProbeId, Ucs>;

pub(crate) fn cross_body_unassessed(
    diagnostics: &[(&[DiagnosticProbe], &ReferenceProbes)],
) -> Option<CrossBodyAgreementUnassessed> {
    let (first, rest) = diagnostics.split_first()?;
    if rest.is_empty() || diagnostics.iter().any(|(probes, _)| probes.is_empty()) {
        return None;
    }
    let mut common: BTreeSet<_> = first
        .0
        .iter()
        .filter(|probe| probe.supported)
        .map(|probe| &probe.probe)
        .collect();
    for (probes, _) in rest {
        if common.is_empty() {
            break;
        }
        let supported: BTreeSet<_> = probes
            .iter()
            .filter(|probe| probe.supported)
            .map(|probe| &probe.probe)
            .collect();
        common.retain(|probe| supported.contains(probe));
    }
    if !common.is_empty() {
        return None;
    }
    let mut disagreements = Vec::new();
    let mut compared_probes = 0;
    let mut values = Vec::with_capacity(diagnostics.len());
    'probes: for (id, value) in first.1 {
        values.clear();
        values.push(value);
        for (_, reference) in rest {
            let Some(value) = reference.get(id) else {
                continue 'probes;
            };
            values.push(value);
        }
        compared_probes += 1;
        for (i, a) in values.iter().enumerate() {
            for b in &values[i + 1..] {
                disagreements.push(delta_e_ucs(**a, **b));
            }
        }
    }
    if disagreements.is_empty() {
        return None;
    }
    disagreements.sort_by(f64::total_cmp);
    let n = disagreements.len();
    let median = (disagreements[(n - 1) / 2] + disagreements[n / 2]) / 2.0;
    let p95 = disagreements[(n * 95).div_ceil(100) - 1];
    Some(CrossBodyAgreementUnassessed {
        median_de_hundredths: (median * 100.0).round() as u32,
        p95_de_hundredths: (p95 * 100.0).round() as u32,
        common_supported_probes: 0,
        compared_probes,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct DiagnosticBudget {
    pub evaluations: u64,
    pub sweeps: usize,
    pub converged: bool,
}

pub(crate) async fn load(
    pool: &SqlitePool,
    config: &WorkerConfig,
    revision: &StoredRealizationRevision,
) -> Result<Option<CameraLocalDiagnostics>, String> {
    let mut conn = pool.acquire().await.map_err(|error| error.to_string())?;
    let artifacts = model_store::artifacts(&mut conn, "realization_revision", revision.id.as_str())
        .await
        .map_err(|error| error.to_string())?;
    drop(conn);
    let Some(artifact) = artifacts
        .iter()
        .find(|artifact| artifact.role == looklab_schema::ArtifactRole::FitDiagnostic)
    else {
        return Ok(None);
    };
    let path = config.blobs.join(artifact.sha256.to_hex());
    let bytes = std::fs::read(path).map_err(|error| error.to_string())?;
    let diagnostics = serde_json::from_slice::<CameraLocalDiagnostics>(&bytes)
        .map_err(|error| format!("fit diagnostics do not decode: {error}"))?;
    if diagnostics.format != DIAGNOSTIC_FORMAT {
        return Ok(None);
    }
    Ok(Some(diagnostics))
}

pub(crate) fn validate(
    diagnostics: &CameraLocalDiagnostics,
    revision: &StoredRealizationRevision,
    sources: &crate::source_identity::NumericalSources,
) -> Result<(), String> {
    if diagnostics.subject != revision.subject
        || diagnostics.target != revision.target
        || diagnostics.realization != SubjectKey::for_realization(&revision.subject)
        || diagnostics.realization_version != revision.version.get()
        || diagnostics.source.fitter != sources.fitter
        || diagnostics.source.evaluator != sources.evaluator
        || diagnostics.source.model != sources.model
        || !diagnostics.budget.converged
        || diagnostics.groups.len() < 2
    {
        return Err("camera-local diagnostics do not bind this revision".to_owned());
    }
    let binding = |role: looklab_schema::ArtifactRole| {
        revision
            .artifacts
            .iter()
            .find(|artifact| artifact.role == role)
            .map(|artifact| artifact.sha256)
    };
    let realization_params = binding(looklab_schema::ArtifactRole::RealizationParams)
        .or_else(|| binding(looklab_schema::ArtifactRole::BodyRealizationParams));
    if binding(looklab_schema::ArtifactRole::InputTransform)
        .is_some_and(|sha| sha != diagnostics.input_transform)
        || realization_params.is_some_and(|sha| sha != diagnostics.realization_params)
        || binding(looklab_schema::ArtifactRole::ControlResponse)
            .is_some_and(|sha| sha != diagnostics.control_response)
        || binding(looklab_schema::ArtifactRole::Gauge).is_some_and(|sha| sha != diagnostics.gauge)
    {
        return Err("camera-local diagnostics name different pinned artifacts".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_common_support_records_descriptive_disagreement() {
        let ids: Vec<_> = looklab_model::probes::v1()
            .probes
            .into_iter()
            .take(2)
            .map(|probe| probe.id)
            .collect();
        let diagnostic = |supported: [bool; 2]| {
            ids.iter()
                .zip(supported)
                .map(|(id, supported)| DiagnosticProbe {
                    probe: id.clone(),
                    post_clip: [20.0, 0.0, 0.0],
                    supported,
                    sigma_de: 10.0,
                })
                .collect::<Vec<_>>()
        };
        let a = diagnostic([true, false]);
        let b = diagnostic([false, true]);
        let a_ref: ReferenceProbes = ids
            .iter()
            .cloned()
            .zip([Ucs::new(20., 0., 0.); 2])
            .collect();
        let b_ref: ReferenceProbes = ids
            .iter()
            .cloned()
            .zip([Ucs::new(23., 0., 0.), Ucs::new(27., 0., 0.)])
            .collect();
        let limitation = cross_body_unassessed(&[(&a, &a_ref), (&b, &b_ref)]).expect("unassessed");
        assert_eq!(limitation.median_de(), 5.0);
        assert_eq!(limitation.p95_de(), 7.0);
        assert_eq!(limitation.common_supported_probes, 0);
        assert_eq!(limitation.compared_probes, 2);
        let mut metrics = looklab_schema::ReportMetrics::new();
        let mut limitations = Vec::new();
        limitation.record_report(&mut limitations, &mut metrics);
        assert_eq!(
            limitations,
            [looklab_schema::Limitation::CrossBodyAgreementUnassessed]
        );
        assert_eq!(
            metrics.get(looklab_schema::MetricKey::CrossBodyDescriptiveMedianDe),
            Some(5.0)
        );
        assert_eq!(
            metrics.get(looklab_schema::MetricKey::CrossBodyDescriptiveP95De),
            Some(7.0)
        );
        assert_eq!(
            metrics.get(looklab_schema::MetricKey::CrossBodyCommonSupportedProbes),
            Some(0.0)
        );
        let b = diagnostic([true, false]);
        assert!(cross_body_unassessed(&[(&a, &a_ref), (&b, &b_ref)]).is_none());
        assert!(cross_body_unassessed(&[(&a, &a_ref)]).is_none());
    }
}
