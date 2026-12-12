// SPDX-License-Identifier: AGPL-3.0-or-later
//! User-facing match formatting, separate from the numerical worker's evaluator closure.

use std::fmt::{self, Write};

use looklab_match::{AssessmentStatus, EQUIVALENCE_TOLERANCE_DE, ResponseBandBasis, SettingsCard};

/// The response component is not an interval on the match's median error.
pub const OVERALL_MATCH_UNCERTAINTY_UNMEASURED: &str =
    "Overall match uncertainty has not been measured.";

/// Describe only the propagated uncertainty from fitted setting adjustments.
pub fn setting_adjustment_uncertainty_text(
    band: Option<f64>,
    basis: Option<ResponseBandBasis>,
) -> String {
    match band {
        None => "Uncertainty from setting adjustments is unassessed.".to_owned(),
        Some(0.0) => {
            "No fitted setting adjustment contributes uncertainty at these settings.".to_owned()
        }
        Some(band) => {
            let value = if band < 0.005 {
                "<0.01".to_owned()
            } else {
                format!("{band:.2}")
            };
            let suffix = basis.map_or("", ResponseBandBasis::suffix);
            format!("Estimated uncertainty from setting adjustments: {value} ΔE{suffix}.")
        }
    }
}

/// The historical core renderer stays pinned to its numerical source revision;
/// user-facing consumers use this renderer rather than interpreting its text.
pub fn render_settings_card(card: &SettingsCard) -> String {
    let mut out = String::new();
    write_settings_card(&mut out, card).expect("writing to a String cannot fail");
    out
}

fn write_settings_card(out: &mut impl Write, card: &SettingsCard) -> fmt::Result {
    writeln!(out, "base sim: {}", card.sim)?;
    writeln!(out, "metric: {}", card.metric.identity())?;
    match &card.output {
        Some(context) => writeln!(out, "output: {}", context.canonical())?,
        None => writeln!(out, "output: not rendered")?,
    }
    if let Some(base) = &card.approximated_base {
        writeln!(
            out,
            "approximation: the target's fitted coefficients approximate the declared base {base}"
        )?;
    }
    if let Some(scope) = &card.destination_scope {
        writeln!(out, "destination realization: {scope}")?;
    }
    for entry in &card.entries {
        write!(out, "  {}: {}", entry.key, entry.value)?;
        if entry.changed {
            write!(out, " (default {})", entry.default_value)?;
        }
        if let Some(label) = entry.coverage.label() {
            write!(out, " [{label}]")?;
        }
        if let Some(absence) = entry.response_covariance_absence {
            write!(out, " [{}]", absence.setting_effect_label())?;
        }
        writeln!(out)?;
    }
    if let Some(note) = &card.exposure_note {
        writeln!(out, "  {note}")?;
    }
    writeln!(
        out,
        "predicted ΔE: median {:.2}, p95 {:.2}",
        card.median_delta_e, card.p95_delta_e
    )?;
    writeln!(
        out,
        "{}",
        setting_adjustment_uncertainty_text(card.sigma_band, Some(card.response_band_basis))
    )?;
    writeln!(out, "{OVERALL_MATCH_UNCERTAINTY_UNMEASURED}")?;
    writeln!(out, "camera discrepancy: {}", card.weight_basis)?;
    let basis = card.response_covariance_basis;
    writeln!(
        out,
        "response covariance: {} assessed, {} single-cluster, {} failed, {} not computed",
        basis.assessed, basis.insufficient_clusters, basis.factorization_failed, basis.not_computed,
    )?;
    writeln!(out, "residual: {}", card.residual_summary)?;
    let joint = match card.joint_uncertainty {
        AssessmentStatus::Assessed => "assessed",
        AssessmentStatus::Partial => "partial",
        AssessmentStatus::Unassessed => "unassessed (no target/camera cross-covariance)",
    };
    writeln!(out, "joint uncertainty: {joint}")?;
    writeln!(
        out,
        "reachability: {} ({} of {} declared points assessed, {} within {:.2} ΔE; {} evaluated, {} within tolerance)",
        card.reachability.status.as_str(),
        card.reachability.assessed,
        card.reachability.declared,
        card.reachability.within_assessed,
        card.reachability.tolerance,
        card.reachability.evaluated,
        card.reachability.within_tolerance,
    )?;
    for region in &card.missed {
        writeln!(
            out,
            "missed: {} {} exceeds the tolerance at {:.1} ΔE ({} probes)",
            region.region, region.layer, region.remaining_delta_e, region.probes
        )?;
    }
    writeln!(
        out,
        "confidence: {} ({})",
        card.confidence.level, card.confidence.reason
    )?;
    if !card.equivalent.is_empty() {
        writeln!(
            out,
            "equivalent settings: {} within {:.1} ΔE of this prediction, not distinguishable on the probes",
            card.equivalent.len(),
            EQUIVALENCE_TOLERANCE_DE
        )?;
        for alternative in &card.equivalent {
            write!(out, "  ")?;
            if alternative.sim != card.sim {
                write!(out, "{} ", alternative.sim)?;
            }
            for (index, change) in alternative.changes.iter().enumerate() {
                if index > 0 {
                    write!(out, ", ")?;
                }
                write!(out, "{} {}", change.key, change.value)?;
            }
            writeln!(out, " (median ΔE {:.2})", alternative.median_delta_e)?;
        }
    }
    if let Some(images) = card.experimental {
        writeln!(
            out,
            "support: experimental estimate resting on {} {}; no region has an independent held-out check",
            images.get(),
            if images.get() == 1 { "image" } else { "images" }
        )?;
        writeln!(
            out,
            "support: the uncertainty used to pick these regions does not include any check against unseen photos"
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_match::{
        Emphasis, MatchOptions, PreparedTarget, TargetSpec, evaluate, settings_card, synth,
    };

    #[test]
    fn settings_card_distinguishes_adjustment_component_from_overall_match_uncertainty() {
        let plan = synth::plan();
        let probes = synth::probes();
        let body = synth::body(6).expect("synthetic body");
        let function = body.target();
        let target = PreparedTarget::new(TargetSpec {
            probes: &probes,
            function: &function,
            uncertainty: None,
            emphasis: Emphasis::Balanced,
            tau: 1.0,
            support_sigma: 1.5,
            density_floor: None,
            appearance: body.appearance(),
        })
        .expect("target");
        let suggestion = evaluate(
            &body.model,
            &target,
            &plan,
            &plan.default,
            &MatchOptions::default(),
        )
        .expect("settings evaluation");
        let mut card = settings_card(&target, &plan, &body.model, &suggestion).expect("card");
        assert_eq!(card.sigma_band, Some(0.0));
        assert_eq!(card.reachability.assessed, 0);
        let score = format!(
            "predicted ΔE: median {:.2}, p95 {:.2}",
            card.median_delta_e, card.p95_delta_e
        );
        for (band, basis, expected) in [
            (
                Some(0.0),
                ResponseBandBasis::ClusterCorrected,
                "No fitted setting adjustment contributes uncertainty at these settings.",
            ),
            (
                Some(2.75),
                ResponseBandBasis::ClusterCorrected,
                "Estimated uncertainty from setting adjustments: 2.75 ΔE.",
            ),
            (
                Some(0.0001),
                ResponseBandBasis::Uncorrected,
                "Estimated uncertainty from setting adjustments: <0.01 ΔE (no small-cluster correction).",
            ),
            (
                Some(1.25),
                ResponseBandBasis::PriorBeforeEvidence,
                "Estimated uncertainty from setting adjustments: 1.25 ΔE (includes prior before evidence).",
            ),
            (
                None,
                ResponseBandBasis::ClusterCorrected,
                "Uncertainty from setting adjustments is unassessed.",
            ),
        ] {
            card.sigma_band = band;
            card.response_band_basis = basis;
            let text = render_settings_card(&card);
            assert!(
                text.contains(&format!(
                    "{score}\n{expected}\nOverall match uncertainty has not been measured.\n"
                )),
                "{text}"
            );
            assert!(
                text.contains("0 of ") && text.contains("declared points assessed"),
                "{text}"
            );
            assert!(
                !text.contains("band ±") && !text.contains("90% band"),
                "{text}"
            );
            let legacy = card.render_text();
            let expected_lines: Vec<_> = legacy
                .lines()
                .filter(|line| !line.starts_with("predicted ΔE:"))
                .collect();
            let presented_lines: Vec<_> = text
                .lines()
                .filter(|line| {
                    !line.starts_with("predicted ΔE:")
                        && *line != expected
                        && *line != OVERALL_MATCH_UNCERTAINTY_UNMEASURED
                })
                .collect();
            assert_eq!(presented_lines, expected_lines);
        }
    }
}
