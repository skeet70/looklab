// SPDX-License-Identifier: AGPL-3.0-or-later
//! Family-only root comparison over an independently bound admission inventory.

use std::collections::{BTreeMap, BTreeSet};

use looklab_model::ProbeId;
use serde::{Deserialize, Serialize};

use crate::gates::{GateReference, RootGateReport, distance, quantile, root_allowances};
use crate::params::TrustParams;

pub const ROOT_CONTEXT_METHOD: &str = "family-root/2-bound-context";

/// Private comparison inputs. A case's observed colour and physical context are
/// fixed independently of all evaluated versions. The caller binds that context
/// and evaluates each version's preclip family Look in it before invoking trust.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoundRootComparisons {
    pub inventory_revision: u64,
    pub inventory_digest: String,
    pub required_admission_ids: Vec<String>,
    pub cases: Vec<BoundRootCase>,
    pub missing: Vec<RootMissingAdmission>,
    pub previous_required: bool,
    pub anchor_required: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BoundRootCase {
    pub case_id: String,
    pub admission_ids: Vec<String>,
    pub probe: ProbeId,
    pub weight: f64,
    pub observed: [f64; 3],
    pub candidate: RootCasePrediction,
    pub previous: RootCasePrediction,
    pub anchor: RootCasePrediction,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
pub enum RootCasePrediction {
    Rendered([f64; 3]),
    Unavailable(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootMissingAdmission {
    pub admission_id: String,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootComparisonStatus {
    Pass,
    Fail,
    NoAdmittedRoots,
    NoReference,
    Insufficient,
}

/// Public aggregate only. Never disclose case IDs or admission-level reasons.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootContextReport {
    pub method: String,
    pub inventory_revision: u64,
    /// Opaque identifier of the worker's private comparison record, never a
    /// digest of the observations. Direct trust protocol callers omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_id: Option<String>,
    pub status: RootComparisonStatus,
    pub required_roots: usize,
    pub cases: usize,
    /// Cases with all required operands, including cases in an incomplete probe.
    pub comparable_cases: usize,
    /// Probes for which every known case has all required operands and weights.
    pub complete_probes: usize,
}

struct UniqueCase<'a> {
    case: &'a BoundRootCase,
    admissions: BTreeSet<&'a str>,
    conflict: bool,
}

fn same_case(a: &BoundRootCase, b: &BoundRootCase, previous: bool, anchor: bool) -> bool {
    a.probe == b.probe
        && a.weight == b.weight
        && a.observed == b.observed
        && a.candidate == b.candidate
        && (!previous || a.previous == b.previous)
        && (!anchor || a.anchor == b.anchor)
}

fn error(prediction: &RootCasePrediction, observed: &[f64; 3]) -> Option<f64> {
    let RootCasePrediction::Rendered(prediction) = prediction else {
        return None;
    };
    let error = distance(prediction, observed);
    error.is_finite().then_some(error)
}

#[derive(Default)]
struct ProbeErrors {
    weight: f64,
    mean: [f64; 3],
    incomplete: bool,
}

/// One deterministic common set of case/probe errors for both reports. The
/// inactive reference on re-anchor is deliberately not part of that set.
pub(crate) fn compare(
    params: &TrustParams,
    input: &BoundRootComparisons,
    reanchor: bool,
    input_valid: bool,
) -> (RootGateReport, RootGateReport) {
    let required: BTreeSet<_> = input
        .required_admission_ids
        .iter()
        .map(String::as_str)
        .collect();
    let previous = input.previous_required;
    let anchor = input.anchor_required && !reanchor;
    let mut complete = input_valid && input.missing.is_empty() && !required.contains("");
    let mut unique: BTreeMap<&str, UniqueCase<'_>> = BTreeMap::new();
    let mut conflicting_probes = BTreeSet::new();
    for case in &input.cases {
        let entry = unique.entry(&case.case_id).or_insert_with(|| UniqueCase {
            case,
            admissions: BTreeSet::new(),
            conflict: false,
        });
        if case.admission_ids.is_empty() || !same_case(entry.case, case, previous, anchor) {
            entry.conflict = true;
            conflicting_probes.insert(&case.probe);
            conflicting_probes.insert(&entry.case.probe);
        }
        entry
            .admissions
            .extend(case.admission_ids.iter().map(String::as_str));
    }
    let mut covered = BTreeSet::new();
    let mut grouped: BTreeMap<&ProbeId, ProbeErrors> = BTreeMap::new();
    let mut comparable_cases = 0;
    for (id, entry) in &unique {
        let case = entry.case;
        covered.extend(entry.admissions.iter().copied());
        let group = grouped.entry(&case.probe).or_default();
        let valid = !id.is_empty()
            && !entry.conflict
            && !entry.admissions.is_empty()
            && entry.admissions.is_subset(&required)
            && case.weight > 0.0
            && case.weight.is_finite()
            && case.observed.iter().all(|v| v.is_finite());
        let errors = [
            error(&case.candidate, &case.observed),
            if previous {
                error(&case.previous, &case.observed)
            } else {
                Some(0.0)
            },
            if anchor {
                error(&case.anchor, &case.observed)
            } else {
                Some(0.0)
            },
        ];
        let [Some(c), Some(p), Some(a)] = errors else {
            group.incomplete = true;
            complete = false;
            continue;
        };
        if !valid {
            group.incomplete = true;
            complete = false;
            continue;
        }
        comparable_cases += 1;
        let total = group.weight + case.weight;
        if group.weight == 0.0 {
            group.mean = [c, p, a];
        } else {
            let fraction = case.weight / total;
            for (mean, value) in group.mean.iter_mut().zip([c, p, a]) {
                *mean += fraction * (value - *mean);
            }
        }
        group.weight = total;
    }
    complete &= covered == required;
    let mut operands = [Vec::new(), Vec::new(), Vec::new()];
    for (probe, group) in grouped {
        if group.incomplete || conflicting_probes.contains(probe) || !group.weight.is_finite() {
            complete = false;
            continue;
        }
        let errors = group.mean;
        if errors.iter().any(|value| !value.is_finite()) {
            complete = false;
            continue;
        }
        for (operand, value) in operands.iter_mut().zip(errors) {
            operand.push(value);
        }
    }
    let no_roots = required.is_empty() && unique.is_empty() && input.missing.is_empty();
    let complete_probes = operands[0].len();
    let report = |reference, active, idx: usize| {
        let (median_allowance, p95_allowance) = root_allowances(params, reference);
        let measured = active && complete_probes > 0;
        let (median, p95, median_reference, p95_reference) = if measured {
            (
                quantile(&operands[0], 0.5),
                quantile(&operands[0], 0.95),
                quantile(&operands[idx], 0.5),
                quantile(&operands[idx], 0.95),
            )
        } else {
            (0.0, 0.0, 0.0, 0.0)
        };
        let status = if !complete {
            RootComparisonStatus::Insufficient
        } else if no_roots {
            RootComparisonStatus::NoAdmittedRoots
        } else if !active {
            RootComparisonStatus::NoReference
        } else if median - median_reference <= median_allowance
            && p95 - p95_reference <= p95_allowance
        {
            RootComparisonStatus::Pass
        } else {
            RootComparisonStatus::Fail
        };
        RootGateReport {
            reference,
            probes: if measured { complete_probes } else { 0 },
            median,
            median_reference,
            median_allowance,
            p95,
            p95_reference,
            p95_allowance,
            pass: matches!(
                status,
                RootComparisonStatus::Pass
                    | RootComparisonStatus::NoAdmittedRoots
                    | RootComparisonStatus::NoReference
            ),
            context: Some(RootContextReport {
                method: ROOT_CONTEXT_METHOD.to_owned(),
                inventory_revision: input.inventory_revision,
                decision_id: None,
                status,
                required_roots: required.len(),
                cases: unique.len(),
                comparable_cases,
                complete_probes,
            }),
        }
    };
    (
        report(GateReference::Previous, previous, 1),
        report(GateReference::Anchor, anchor, 2),
    )
}
