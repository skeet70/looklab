// SPDX-License-Identifier: AGPL-3.0-or-later
//! Settings recovery by the assessed-value search (docs/04 §3, 09 P2.3).

use looklab_match::synth::{self, SyntheticBody};
use looklab_match::{
    ControlCoverage, EQUIVALENCE_TOLERANCE_DE, Emphasis, MatchModel, MatchOptions, MatchOutcome,
    Plan, PreparedTarget, Settings, TargetSpec, optimize, settings_card,
};
use looklab_model::ProbeSet;
use looklab_model::realization::{ControlValue, Delta, LayerDelta, LayerKind};
use looklab_schema::ControlKey;

fn key(name: &str) -> ControlKey {
    ControlKey::new(name).expect("key")
}

fn control(plan: &Plan, name: &str) -> usize {
    plan.by_key[&key(name)]
}

fn prepared<'a>(
    probes: &'a ProbeSet,
    function: &'a synth::RealizationTarget,
    truth: &SyntheticBody,
) -> PreparedTarget<'a> {
    PreparedTarget::new(TargetSpec {
        probes,
        function,
        uncertainty: None,
        emphasis: Emphasis::Balanced,
        tau: 1.0,
        support_sigma: 1.5,
        density_floor: None,
        appearance: truth.appearance(),
    })
    .expect("target")
}

fn search(model: &MatchModel, target: &PreparedTarget<'_>, plan: &Plan) -> MatchOutcome {
    optimize(
        std::slice::from_ref(model),
        target,
        plan,
        &MatchOptions::default(),
    )
    .expect("optimize")
}

fn same_plan_values(plan: &Plan, left: &Settings, right: &Settings) -> bool {
    plan.plan_controls
        .iter()
        .all(|&control| plan.value(control, left) == plan.value(control, right))
}

fn median_delta(model: &MatchModel, target: &PreparedTarget<'_>, settings: &Settings) -> f64 {
    let realization = model.realize(settings).expect("realize");
    let mut values: Vec<f64> = target
        .supported
        .iter()
        .map(|index| {
            let probe = &target.probes.probes[*index];
            let prediction = model.scored_ucs(target.metric(), &realization, probe.xyz);
            let expected = target.target[*index];
            let delta = [
                prediction.j - expected.j,
                prediction.a - expected.a,
                prediction.b - expected.b,
            ];
            (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt()
        })
        .collect();
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn labels(plan: &Plan, settings: &Settings) -> String {
    plan.plan_controls
        .iter()
        .map(|&control| {
            format!(
                "{}={}",
                plan.key(control),
                plan.current_label(control, settings)
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn tone(entries: Vec<(u32, f64)>) -> Delta {
    Delta {
        layers: vec![LayerDelta {
            layer: LayerKind::Tone,
            entries,
        }],
    }
}

/// The default, a value the CRM support records, or any step of a fixed-EV exposure control.
fn assessed(model: &MatchModel, plan: &Plan, control: usize, value: &ControlValue) -> bool {
    let domain = &plan.domains[control];
    let crm = &model.crm;
    let fixed = crm.exposure.steps.iter().any(|step| step.key == domain.key)
        && !crm.controls.iter().any(|entry| entry.key == domain.key);
    value == domain.default_value()
        || fixed
        || crm
            .support
            .observed(&domain.key)
            .is_some_and(|support| support.observed.contains(value))
}

#[test]
fn gradual_responses_recover_the_truth_or_an_equivalent_setting() {
    let plan = synth::plan();
    let probes = synth::probes();
    for seed in 0..6 {
        let truth = synth::identifiable_body(seed).expect("synthetic body");
        let function = truth.target();
        let target = prepared(&probes, &function, &truth);
        let outcome = search(&truth.model, &target, &plan);
        let best = &outcome.results[0];
        if same_plan_values(&plan, &best.settings, &truth.settings) {
            continue;
        }
        let truth_delta = median_delta(&truth.model, &target, &truth.settings);
        assert!(
            (best.median_delta_e - truth_delta).abs() <= EQUIVALENCE_TOLERANCE_DE
                && !outcome.equivalent.is_empty(),
            "seed {seed}: {} at median ΔE {:.3}, truth {} at {truth_delta:.3}, {} equivalent",
            labels(&plan, &best.settings),
            best.median_delta_e,
            labels(&plan, &truth.settings),
            outcome.equivalent.len()
        );
    }
}

/// Highlight tone moves `u + v` per step and shadow tone `u - v`; the truth `(+2, -2)` is `8v`,
/// which neither control reaches alone.
#[test]
fn coupled_tone_controls_on_one_layer_are_recovered_jointly() {
    let plan = synth::plan();
    let probes = synth::probes();
    let mut truth = synth::identifiable_body(1).expect("synthetic body");
    for response in &mut truth.model.crm.controls {
        let sign = match response.key.as_str() {
            "highlight_tone" => 1.0,
            "shadow_tone" => -1.0,
            _ => continue,
        };
        for value in &mut response.values {
            let ControlValue::Step(step) = value.value else {
                continue;
            };
            let strength = step as f64;
            value.delta = tone(vec![(1, 0.06 * strength), (3, sign * 0.02 * strength)]);
        }
    }
    truth.model = truth
        .model
        .with_crm(truth.model.crm.clone())
        .expect("model");
    let mut settings = plan.default.clone();
    plan.set(
        control(&plan, "highlight_tone"),
        plan.domains[control(&plan, "highlight_tone")]
            .index_of(&ControlValue::Step(4))
            .expect("+2"),
        &mut settings,
    );
    plan.set(
        control(&plan, "shadow_tone"),
        plan.domains[control(&plan, "shadow_tone")]
            .index_of(&ControlValue::Step(-4))
            .expect("-2"),
        &mut settings,
    );
    truth.settings = settings;
    let function = truth.target();
    let target = prepared(&probes, &function, &truth);
    let best = &search(&truth.model, &target, &plan).results[0];
    for name in ["highlight_tone", "shadow_tone"] {
        assert_eq!(
            plan.value(control(&plan, name), &best.settings),
            plan.value(control(&plan, name), &truth.settings),
            "{}",
            labels(&plan, &best.settings)
        );
    }
}

#[test]
fn an_unassessed_value_is_never_recommended() {
    let plan = synth::plan();
    let probes = synth::probes();
    let mut checked = 0;
    for seed in 0..4 {
        let mut truth = synth::body(seed).expect("synthetic body");
        let color = key("color");
        let Some(needle) = truth.settings.get(&color).cloned() else {
            continue;
        };
        let support = truth
            .model
            .crm
            .support
            .controls
            .iter_mut()
            .find(|entry| entry.key == color)
            .expect("color support");
        support.observed.retain(|value| *value != needle);
        let index = control(&plan, "color");
        let default = plan.domains[index].default_value().clone();
        if support.observed != [default.clone()] {
            continue;
        }
        let function = truth.target();
        let target = prepared(&probes, &function, &truth);
        let outcome = search(&truth.model, &target, &plan);
        for suggestion in outcome.results.iter().chain(&outcome.equivalent) {
            for &plan_control in &plan.plan_controls {
                let value = plan.value(plan_control, &suggestion.settings);
                assert!(
                    assessed(&truth.model, &plan, plan_control, &value),
                    "seed {seed}: {} recommends unassessed {}",
                    labels(&plan, &suggestion.settings),
                    plan.key(plan_control)
                );
            }
        }
        let best = &outcome.results[0];
        assert_eq!(plan.value(index, &best.settings), default);
        let card = settings_card(&target, &plan, &truth.model, best).expect("card");
        let entry = card
            .entries
            .iter()
            .find(|entry| entry.key == color)
            .expect("color entry");
        assert_eq!(entry.coverage, ControlCoverage::Unassessed);
        assert!(
            card.render_text()
                .contains("no non-default evidence; response uncertainty unassessed")
        );
        checked += 1;
    }
    assert!(checked > 0);
}

/// The searched model renders highlight tone +1.5 as the truth renders +2 and nudges its own +2,
/// so the search lands on +1.5 while the true +2 stays within the tolerance.
#[test]
fn a_missed_truth_within_tolerance_is_reported_as_equivalent() {
    let plan = synth::plan();
    let probes = synth::probes();
    let mut truth = synth::identifiable_body(2).expect("synthetic body");
    let highlight = control(&plan, "highlight_tone");
    let true_step = plan.domains[highlight]
        .index_of(&ControlValue::Step(4))
        .expect("+2");
    plan.set(highlight, true_step, &mut truth.settings);
    let function = truth.target();
    let target = prepared(&probes, &function, &truth);

    let mut crm = truth.model.crm.clone();
    let response = crm
        .controls
        .iter_mut()
        .find(|entry| entry.key.as_str() == "highlight_tone")
        .expect("highlight response");
    let true_delta = response
        .values
        .iter()
        .find(|value| value.value == ControlValue::Step(4))
        .expect("+2 response")
        .delta
        .clone();
    for value in &mut response.values {
        if value.value == ControlValue::Step(3) {
            value.delta = true_delta.clone();
        } else if value.value == ControlValue::Step(4) {
            for layer in &mut value.delta.layers {
                for (_, coefficient) in &mut layer.entries {
                    *coefficient *= 0.9;
                }
            }
        }
    }
    let searched = truth.model.with_crm(crm).expect("model");

    let outcome = search(&searched, &target, &plan);
    let best = &outcome.results[0];
    assert_eq!(
        plan.value(highlight, &best.settings),
        ControlValue::Step(3),
        "{}",
        labels(&plan, &best.settings)
    );
    let missed = outcome
        .equivalent
        .iter()
        .find(|suggestion| same_plan_values(&plan, &suggestion.settings, &truth.settings))
        .expect("the true settings are listed as equivalent");
    assert!(
        (missed.median_delta_e - best.median_delta_e).abs() <= EQUIVALENCE_TOLERANCE_DE,
        "{} vs {}",
        missed.median_delta_e,
        best.median_delta_e
    );
    let mut card = settings_card(&target, &plan, &searched, best).expect("card");
    card.equivalent = looklab_match::equivalent_settings(&plan, &outcome);
    let listed = card
        .equivalent
        .iter()
        .find(|alternative| {
            alternative.changes.len() == 1
                && alternative.changes[0].key.as_str() == "highlight_tone"
        })
        .expect("the true highlight tone is listed");
    assert_eq!(listed.changes[0].value, "+2");
    assert!(card.render_text().contains("equivalent settings"));
}
