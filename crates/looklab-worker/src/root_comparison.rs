// SPDX-License-Identifier: AGPL-3.0-or-later
//! Compare family Looks in a frozen root camera context, independently of training pools.

use std::collections::{BTreeMap, BTreeSet};

use looklab_model::Look;
use looklab_schema::FamilyTargetId;
use looklab_server::{
    ContributionId,
    root_context::{self, FamilyInventory, RootBinding},
};
use looklab_trust::{
    BoundRootCase, BoundRootComparisons, GateReport, RootCasePrediction, RootMissingAdmission,
};
use serde_json::json;
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    Result, WorkerConfig, WorkerError,
    refit::{GaugeConvention, ReleaseRecord},
    root_context_binding,
};

pub(crate) struct FamilyOperand<'a> {
    pub target: FamilyTargetId,
    pub look: &'a Look,
    pub gauge: f64,
    pub wb_reference: std::result::Result<String, String>,
}

pub(crate) struct SavedFamilyOperand<'a> {
    pub target: FamilyTargetId,
    pub look: &'a Look,
    pub record: &'a ReleaseRecord,
}

impl<'a> SavedFamilyOperand<'a> {
    async fn resolve(&self, pool: &SqlitePool, config: &WorkerConfig) -> FamilyOperand<'a> {
        let wb_reference = match self.record.gauge_convention {
            GaugeConvention::Relative => {
                root_context_binding::saved_wb_reference(pool, config, &self.target, self.record)
                    .await
            }
            GaugeConvention::LegacyAbsoluteHeader => {
                Err("reference has no relative exposure gauge".to_owned())
            }
        };
        FamilyOperand {
            target: self.target.clone(),
            look: self.look,
            gauge: self.record.gauge,
            wb_reference,
        }
    }
}

impl FamilyOperand<'_> {
    fn predictions(
        &self,
        renderer: &std::result::Result<root_context_binding::BoundRenderer<'_>, String>,
        binding: &RootBinding,
    ) -> Vec<RootCasePrediction> {
        let rendered = match (&self.wb_reference, renderer) {
            (Ok(wb), Ok(renderer)) => renderer.render(self.look, self.gauge, wb),
            (Err(reason), _) | (_, Err(reason)) => Err(reason.clone()),
        };
        match rendered {
            Ok(values) if values.len() == binding.cases.len() => values
                .into_iter()
                .map(|value| match value {
                    Ok(jab) => RootCasePrediction::Rendered(jab),
                    Err(reason) => RootCasePrediction::Unavailable(reason),
                })
                .collect(),
            Ok(_) => unavailable(binding, "bound renderer returned an incomplete case set"),
            Err(reason) => unavailable(binding, &reason),
        }
    }
}

fn unavailable(binding: &RootBinding, reason: &str) -> Vec<RootCasePrediction> {
    vec![RootCasePrediction::Unavailable(reason.to_owned()); binding.cases.len()]
}

pub(crate) struct Decision {
    pub input: BoundRootComparisons,
    decision_id: Option<String>,
    candidate: FamilyTargetId,
    previous: Option<FamilyTargetId>,
    anchor: Option<FamilyTargetId>,
}

impl Decision {
    /// An unavailable required root remains in the inventory. Rendering never
    /// substitutes the candidate, a current body model, or a different context
    /// for an unavailable historical operand.
    pub async fn prepare(
        pool: &SqlitePool,
        config: &WorkerConfig,
        inventory: &FamilyInventory,
        candidate: &FamilyOperand<'_>,
        previous: Option<&SavedFamilyOperand<'_>>,
        anchor: Option<&SavedFamilyOperand<'_>>,
        anchor_required: bool,
    ) -> Result<Option<Self>> {
        if !inventory.state.is_bound() {
            return Ok(None);
        }
        let mut input = BoundRootComparisons {
            inventory_revision: u64::try_from(inventory.state.revision)
                .map_err(|_| WorkerError::Data("negative root inventory revision".to_owned()))?,
            inventory_digest: inventory.digest.clone(),
            required_admission_ids: Vec::with_capacity(inventory.roots.len()),
            cases: Vec::new(),
            missing: Vec::new(),
            previous_required: previous.is_some(),
            anchor_required,
        };
        let any_context = inventory.roots.iter().any(|root| root.binding.is_some());
        let previous_operand = match previous.filter(|_| any_context) {
            Some(reference) => Some(reference.resolve(pool, config).await),
            None => None,
        };
        let anchor_operand = match anchor.filter(|_| any_context && anchor_required) {
            Some(reference) => Some(reference.resolve(pool, config).await),
            None => None,
        };
        for root in &inventory.roots {
            let admission_id = root.admission.id.as_str().to_owned();
            input.required_admission_ids.push(admission_id.clone());
            let Some(binding) = &root.binding else {
                input.missing.push(RootMissingAdmission {
                    admission_id,
                    reason: root
                        .missing
                        .clone()
                        .unwrap_or_else(|| "bound context unavailable".to_owned()),
                });
                continue;
            };
            let renderer = root_context_binding::load_bound_renderer(pool, config, binding).await;
            let candidate = candidate.predictions(&renderer, binding);
            let previous = match &previous_operand {
                Some(previous) => previous.predictions(&renderer, binding),
                None => unavailable(binding, "no preceding family release"),
            };
            let anchor = match &anchor_operand {
                Some(anchor) => anchor.predictions(&renderer, binding),
                _ => unavailable(binding, "no active cumulative anchor"),
            };
            for (((case, candidate), previous), anchor) in binding
                .cases
                .iter()
                .zip(candidate)
                .zip(previous)
                .zip(anchor)
            {
                input.cases.push(BoundRootCase {
                    case_id: case.case_id.clone(),
                    admission_ids: vec![admission_id.clone()],
                    probe: case.probe.clone(),
                    weight: 1.0,
                    observed: case.observed,
                    candidate,
                    previous,
                    anchor,
                });
            }
        }
        Ok(Some(Self {
            input,
            decision_id: (!inventory.roots.is_empty()).then(|| uuid::Uuid::new_v4().to_string()),
            candidate: candidate.target.clone(),
            previous: previous.map(|operand| operand.target.clone()),
            anchor: anchor.map(|operand| operand.target.clone()),
        }))
    }

    pub fn attach(&self, report: &mut GateReport) {
        for root in [&mut report.root_previous, &mut report.root_anchor] {
            if let Some(context) = &mut root.context {
                context.decision_id.clone_from(&self.decision_id);
            }
        }
    }

    /// Keep the per-admission cases private. Their union, with the common
    /// inventory metadata, reconstructs exactly the operands of the trust gate.
    /// All rows of a decision are erased if any contributing root is withdrawn.
    pub async fn record(
        &self,
        conn: &mut SqliteConnection,
        inventory: &FamilyInventory,
    ) -> Result<()> {
        let Some(id) = &self.decision_id else {
            return Ok(());
        };
        let mut by_contribution: BTreeMap<ContributionId, BTreeSet<&str>> = BTreeMap::new();
        for root in &inventory.roots {
            by_contribution
                .entry(root.admission.contribution.clone())
                .or_default()
                .insert(root.admission.id.as_str());
        }
        let rows = by_contribution
            .into_iter()
            .map(|(contribution, admissions)| {
                let cases: Vec<_> = self
                    .input
                    .cases
                    .iter()
                    .filter(|case| {
                        case.admission_ids
                            .iter()
                            .any(|id| admissions.contains(id.as_str()))
                    })
                    .collect();
                let missing: Vec<_> = self
                    .input
                    .missing
                    .iter()
                    .filter(|entry| admissions.contains(entry.admission_id.as_str()))
                    .collect();
                (
                    contribution,
                    json!({
                        "method": root_context::BOUND_METHOD,
                        "inventory_revision": self.input.inventory_revision,
                        "inventory_digest": self.input.inventory_digest,
                        "candidate": self.candidate,
                        "previous": self.previous,
                        "anchor": self.anchor,
                        "previous_required": self.input.previous_required,
                        "anchor_required": self.input.anchor_required,
                        "admissions": admissions,
                        "cases": cases,
                        "missing": missing,
                    }),
                )
            })
            .collect::<Vec<_>>();
        root_context::record_decision(conn, inventory, id, &rows).await?;
        Ok(())
    }
}
