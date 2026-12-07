// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_model::realization::Settings;
use looklab_schema::{Affects, SimKey};
use std::collections::BTreeSet;

use crate::domain::AssessedDomain;
use crate::error::{MatchError, Result};
use crate::linear::{LinearCache, ProbeSubset};
use crate::metric::{OutputContext, ScoringMetric};
use crate::model::MatchModel;
use crate::search_space::SearchSpace;
use crate::settings::Plan;
use crate::target::PreparedTarget;

pub const OPTIMIZER_VERSION: &str = "looklab-match/4";
pub const PREVIOUS_OPTIMIZER_VERSION: &str = "looklab-match/3";

/// The rendered-metric search before [`OPTIMIZER_VERSION`]. Its links still decode and rerun
/// under the current search.
pub const SUPERSEDED_OPTIMIZER_VERSION: &str = "looklab-match/2";

pub const PRE_CLIP_OPTIMIZER_VERSION: &str = "looklab-match/1";

/// Predicted median ΔE difference within which two settings are indistinguishable on the
/// probes (P2.3).
pub const EQUIVALENCE_TOLERANCE_DE: f64 = 0.5;

#[derive(Clone, Debug, PartialEq)]
pub struct MatchOptions {
    pub beta: f64,
    pub probe_subset: usize,
    pub max_relinearizations: usize,
    pub top_sims: usize,
    /// Runner-up combinations per search group rescored exactly.
    pub alternatives: usize,
    pub top_results: usize,
}

impl Default for MatchOptions {
    fn default() -> Self {
        Self {
            beta: 0.25,
            probe_subset: 500,
            max_relinearizations: 3,
            top_sims: 3,
            alternatives: 2,
            top_results: 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub sim: SimKey,
    pub settings: Settings,
    pub objective: f64,
    pub median_delta_e: f64,
    pub p95_delta_e: f64,
    pub max_delta_e: f64,
    pub sigma_band: Option<f64>,
    pub response_covariance_absence: Option<looklab_model::file::ResponseCovarianceAbsence>,
    pub response_covariance_basis: ResponseCovarianceBasis,
    pub weight_basis: looklab_schema::WeightBasisCounts,
    pub metric: ScoringMetric,
    pub output: Option<OutputContext>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResponseCovarianceBasis {
    pub assessed: usize,
    pub insufficient_clusters: usize,
    pub factorization_failed: usize,
    pub not_computed: usize,
    pub applied: bool,
}

impl ResponseCovarianceBasis {
    fn count(
        &mut self,
        model: &MatchModel,
        used: impl Fn(&looklab_model::realization::ResponseParamId) -> bool,
    ) {
        use looklab_model::file::ResponseCovarianceAbsence;
        for id in model.crm.parameter_ids().iter().filter(|id| used(id)) {
            let absence = model.covariance.as_ref().map_or(
                Some(ResponseCovarianceAbsence::NotComputed),
                |covariance| {
                    covariance
                        .missing
                        .iter()
                        .find(|entry| &entry.parameter == id)
                        .map(|entry| entry.reason)
                },
            );
            match absence {
                None => self.assessed += 1,
                Some(ResponseCovarianceAbsence::NotComputed) => self.not_computed += 1,
                Some(ResponseCovarianceAbsence::FactorizationFailed) => {
                    self.factorization_failed += 1
                }
                Some(ResponseCovarianceAbsence::InsufficientClusters) => {
                    self.insufficient_clusters += 1
                }
            }
        }
    }

    fn beta(&mut self, requested: f64) -> f64 {
        self.applied = self.assessed > 0
            && self.not_computed == 0
            && self.factorization_failed == 0
            && self.insufficient_clusters == 0
            && requested != 0.0;
        if self.applied { requested } else { 0.0 }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunStats {
    pub sims_considered: usize,
    pub sims_kept: usize,
    pub supported_probes: usize,
    pub probe_subset: usize,
    pub linear_evaluations: usize,
    pub exact_evaluations: usize,
    pub relinearizations: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MatchOutcome {
    pub results: Vec<Suggestion>,
    /// Evaluated settings distinct from `results[0]` whose median ΔE lies within
    /// [`EQUIVALENCE_TOLERANCE_DE`] of it, in objective order.
    pub equivalent: Vec<Suggestion>,
    pub stats: RunStats,
}

/// Searches each kept sim's [`SearchSpace`]: every assessed combination within a dependency
/// group on the linearized objective, coordinate descent between groups until none improves,
/// an exact one- and two-control step descent on a coarse subset, then relinearization at the
/// result until it is a fixed point. The results, each group's runners-up and the other sims'
/// results are rescored exactly on every supported probe.
pub fn optimize(
    models: &[MatchModel],
    target: &PreparedTarget<'_>,
    plan: &Plan,
    options: &MatchOptions,
) -> Result<MatchOutcome> {
    if models.is_empty() {
        return Err(MatchError::NoSims);
    }
    let mut seen = BTreeSet::new();
    for model in models {
        if model.crm.epoch != plan.epoch {
            return Err(MatchError::WrongEpoch(
                model.sim().to_string(),
                model.crm.epoch,
                plan.epoch,
            ));
        }
        if !seen.insert(model.sim().as_str().to_string()) {
            return Err(MatchError::Schema(format!(
                "duplicate control-response model for {}",
                model.sim()
            )));
        }
    }

    if let Some(domain) = plan.assessed() {
        let domains: std::collections::BTreeMap<_, _> = models
            .iter()
            .map(|model| (model.sim().clone(), domain.clone()))
            .collect();
        return optimize_scoped(models, target, plan, options, &domains);
    }

    let subset = target.subset(options.probe_subset);
    let coarse = coarse_subset(target, 64);
    let mut stats = RunStats {
        sims_considered: models.len(),
        supported_probes: target.supported.len(),
        probe_subset: subset.indices.len(),
        ..RunStats::default()
    };
    let spaces: Vec<SearchSpace> = models
        .iter()
        .map(|model| SearchSpace::new(plan, model))
        .collect();
    let mut basis = ResponseCovarianceBasis::default();
    for (model, space) in models.iter().zip(&spaces) {
        basis.count(model, |id| {
            plan.by_key.get(&id.control).is_some_and(|&control| {
                space.values(control).iter().any(|&value| {
                    let settings = Settings::new().with(
                        id.control.clone(),
                        plan.domains[control].values[value].clone(),
                    );
                    crate::covariance::value_weight(&model.crm, &settings, &id.control, &id.value)
                        != 0.0
                })
            })
        });
    }
    let beta = basis.beta(options.beta);

    let mut pruned: Vec<(f64, usize)> = Vec::with_capacity(models.len());
    for (index, model) in models.iter().enumerate() {
        let score = prune_sim(
            model,
            plan,
            &spaces[index],
            target,
            &subset,
            &coarse,
            &mut stats,
        )?;
        pruned.push((score, index));
    }
    pruned.sort_by(|left, right| left.0.total_cmp(&right.0));
    pruned.truncate(options.top_sims.max(1));
    stats.sims_kept = pruned.len();

    let mut candidates: Vec<(usize, Vec<usize>)> = Vec::new();
    let mut caches: Vec<Option<LinearCache>> = (0..models.len()).map(|_| None).collect();
    for (_score, index) in pruned {
        let space = &spaces[index];
        let groups = space.groups(plan)?;
        let inflation = inflation_table(plan, &models[index]);
        let mut values = value_indices(plan, &plan.default);
        let mut cache = LinearCache::for_search(
            &models[index],
            plan,
            target,
            &plan.default,
            &subset,
            beta,
            space,
        )?;
        let mut linearization = 0;
        let runners_up = loop {
            let descent = GroupDescent {
                cache: &cache,
                space,
                inflation: &inflation,
                groups: &groups,
            };
            let (found, mut runners_up) =
                descent.run(&values, options.alternatives, &mut stats.linear_evaluations);
            let (polished, neighbors) = exact_polish(
                &cache,
                plan,
                space,
                &groups,
                target,
                &coarse,
                &found,
                options.alternatives * groups.len(),
                &mut stats.exact_evaluations,
            )?;
            runners_up.extend(neighbors);
            if polished != found {
                push_unique(&mut candidates, index, found);
            }
            let moved = polished != values;
            values = polished;
            if !moved || linearization == options.max_relinearizations {
                break runners_up;
            }
            linearization += 1;
            stats.relinearizations += 1;
            cache =
                cache.relinearized(plan, target, &settings_at(plan, &values), &subset, space)?;
        };
        push_unique(&mut candidates, index, values);
        for runner_up in runners_up {
            push_unique(&mut candidates, index, runner_up);
        }
        caches[index] = Some(cache);
    }

    let full = target.full_subset();
    let mut scored: Vec<Suggestion> = Vec::with_capacity(candidates.len());
    for (sim, values) in candidates {
        let Some(cache) = caches[sim].as_ref() else {
            continue;
        };
        let settings = settings_at(plan, &values);
        let exact = exact_score(cache, target, plan, &full, &settings, beta)?;
        stats.exact_evaluations += 1;
        if !exact.rankable {
            continue;
        }
        let output = target.optional_output_context(&models[sim], &settings)?;
        scored.push(Suggestion {
            sim: models[sim].sim().clone(),
            response_covariance_absence: models[sim].response_covariance_absence(&settings),
            response_covariance_basis: basis,
            sigma_band: exact.band(),
            settings,
            objective: exact.objective,
            median_delta_e: quantile(&exact.deltas, 0.5),
            p95_delta_e: quantile(&exact.deltas, 0.95),
            max_delta_e: exact.deltas.last().copied().unwrap_or(0.0),
            weight_basis: models[sim].weight_basis_counts(target),
            metric: target.metric(),
            output,
        });
    }
    ranked_outcome(scored, options, stats)
}

fn ranked_outcome(
    mut scored: Vec<Suggestion>,
    options: &MatchOptions,
    stats: RunStats,
) -> Result<MatchOutcome> {
    scored.sort_by(|left, right| left.objective.total_cmp(&right.objective));
    let Some(best) = scored.first() else {
        return Err(MatchError::NoRankableCandidate);
    };
    let equivalent = scored[1..]
        .iter()
        .filter(|suggestion| {
            (suggestion.median_delta_e - best.median_delta_e).abs() <= EQUIVALENCE_TOLERANCE_DE
        })
        .cloned()
        .collect();
    scored.truncate(options.top_results.max(1));
    Ok(MatchOutcome {
        results: scored,
        equivalent,
        stats,
    })
}

/// Scores `settings` on `model` exactly on every supported probe.
///
/// # Errors
/// A realization failure, or [`MatchError::NoRankableCandidate`] when the covariance
/// objective is unavailable at `settings`.
pub fn evaluate(
    model: &MatchModel,
    target: &PreparedTarget<'_>,
    plan: &Plan,
    settings: &Settings,
    options: &MatchOptions,
) -> Result<Suggestion> {
    evaluate_with_response_method(
        model,
        target,
        plan,
        settings,
        options,
        ResponseRankingMethod::Joint,
    )
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseRankingMethod {
    Legacy,
    #[default]
    Joint,
}

pub fn evaluate_with_response_method(
    model: &MatchModel,
    target: &PreparedTarget<'_>,
    plan: &Plan,
    settings: &Settings,
    options: &MatchOptions,
    method: ResponseRankingMethod,
) -> Result<Suggestion> {
    let full = target.full_subset();
    let mut basis = ResponseCovarianceBasis::default();
    basis.count(model, |id| {
        crate::covariance::value_weight(&model.crm, settings, &id.control, &id.value) != 0.0
    });
    let beta = if method == ResponseRankingMethod::Legacy {
        options.beta
    } else {
        basis.beta(options.beta)
    };
    let cache = LinearCache::new(model, plan, target, &plan.default, &full, beta)?;
    let exact = exact_score(&cache, target, plan, &full, settings, beta)?;
    if !exact.rankable {
        return Err(MatchError::NoRankableCandidate);
    }
    Ok(Suggestion {
        sim: model.sim().clone(),
        response_covariance_absence: model.response_covariance_absence(settings),
        response_covariance_basis: basis,
        settings: settings.clone(),
        objective: exact.objective,
        median_delta_e: quantile(&exact.deltas, 0.5),
        p95_delta_e: quantile(&exact.deltas, 0.95),
        max_delta_e: exact.deltas.last().copied().unwrap_or(0.0),
        sigma_band: exact.band(),
        weight_basis: model.weight_basis_counts(target),
        metric: target.metric(),
        output: target.optional_output_context(model, settings)?,
    })
}

fn push_unique(candidates: &mut Vec<(usize, Vec<usize>)>, sim: usize, values: Vec<usize>) {
    if !candidates
        .iter()
        .any(|(other, existing)| *other == sim && *existing == values)
    {
        candidates.push((sim, values));
    }
}

fn value_indices(plan: &Plan, settings: &Settings) -> Vec<usize> {
    (0..plan.domains.len())
        .map(|control| plan.value_index(control, settings))
        .collect()
}

fn settings_at(plan: &Plan, values: &[usize]) -> Settings {
    let mut settings = plan.default.clone();
    for (control, value) in values.iter().enumerate() {
        plan.set(control, *value, &mut settings);
    }
    settings
}

/// `[control][value]` support variance multiplier, as [`LinearCache::score`] applies it.
fn inflation_table(plan: &Plan, model: &MatchModel) -> Vec<Vec<f64>> {
    let support = &model.crm.support;
    plan.domains
        .iter()
        .map(|domain| match support.observed(&domain.key) {
            Some(control) => domain
                .values
                .iter()
                .map(|value| support.value_inflation(control, value))
                .collect(),
            None => vec![1.0; domain.values.len()],
        })
        .collect()
}

struct GroupDescent<'a> {
    cache: &'a LinearCache,
    space: &'a SearchSpace,
    inflation: &'a [Vec<f64>],
    groups: &'a [Vec<usize>],
}

/// One group's combinations ranked on the linearized objective, best first.
struct GroupRanking {
    current: f64,
    ranked: Vec<(f64, Vec<usize>)>,
}

impl GroupDescent<'_> {
    /// The settings where no group improves, and each group's best `alternatives`
    /// combinations other than its chosen one there.
    fn run(
        &self,
        start: &[usize],
        alternatives: usize,
        evaluations: &mut usize,
    ) -> (Vec<usize>, Vec<Vec<usize>>) {
        let mut values = start.to_vec();
        let rankings = loop {
            let mut improved = false;
            let mut rankings = Vec::with_capacity(self.groups.len());
            for group in self.groups {
                let ranking = self.rank(group, &values, alternatives + 1, evaluations);
                if let Some((score, combination)) = ranking.ranked.first()
                    && score + 1e-12 < ranking.current
                {
                    for (member, value) in group.iter().zip(combination) {
                        values[*member] = *value;
                    }
                    improved = true;
                }
                rankings.push(ranking);
            }
            if !improved {
                break rankings;
            }
        };
        let mut runners_up = Vec::new();
        for (group, ranking) in self.groups.iter().zip(rankings) {
            for (_, combination) in ranking
                .ranked
                .into_iter()
                .filter(|(_, combination)| {
                    group
                        .iter()
                        .zip(combination)
                        .any(|(member, value)| values[*member] != *value)
                })
                .take(alternatives)
            {
                let mut alternative = values.clone();
                for (member, value) in group.iter().zip(combination) {
                    alternative[*member] = value;
                }
                runners_up.push(alternative);
            }
        }
        (values, runners_up)
    }

    /// Scores every assessed combination of `group` with the other controls at `values`.
    /// Each score is summed from per-value and per-pair probe sums of the members'
    /// contributions.
    fn rank(
        &self,
        group: &[usize],
        values: &[usize],
        keep: usize,
        evaluations: &mut usize,
    ) -> GroupRanking {
        let cache = self.cache;
        let probes = cache.weights.len();
        let mut residual = vec![[0.0_f64; 3]; probes];
        for (probe, slot) in residual.iter_mut().enumerate() {
            for channel in 0..3 {
                slot[channel] = cache.target[probe][channel] - cache.output[probe][channel];
            }
            for (control, value) in values.iter().enumerate() {
                if group.contains(&control) {
                    continue;
                }
                let contribution = cache.contributions[probe][control][*value];
                for channel in 0..3 {
                    slot[channel] -= contribution[channel];
                }
            }
        }
        let mut constant = 0.0_f64;
        for (probe, slot) in residual.iter().enumerate() {
            constant += cache.weights[probe] * dot(*slot, *slot);
        }
        let mut trace_rest = 0.0_f64;
        let mut inflation_rest = 1.0_f64;
        for (control, value) in values.iter().enumerate() {
            if group.contains(&control) {
                continue;
            }
            trace_rest += self.trace_sum(control, *value);
            inflation_rest = inflation_rest.max(self.inflation[control][*value]);
        }

        let candidates: Vec<&[usize]> = group
            .iter()
            .map(|control| self.space.values(*control))
            .collect();
        let mut linear: Vec<Vec<f64>> = Vec::with_capacity(group.len());
        let mut traces: Vec<Vec<f64>> = Vec::with_capacity(group.len());
        for (member, control) in group.iter().enumerate() {
            let mut row = Vec::with_capacity(candidates[member].len());
            let mut trace_row = Vec::with_capacity(candidates[member].len());
            for value in candidates[member] {
                let mut sum = 0.0_f64;
                for (probe, slot) in residual.iter().enumerate() {
                    let contribution = cache.contributions[probe][*control][*value];
                    sum += cache.weights[probe]
                        * (dot(contribution, contribution) - 2.0 * dot(*slot, contribution));
                }
                row.push(sum);
                trace_row.push(self.trace_sum(*control, *value));
            }
            linear.push(row);
            traces.push(trace_row);
        }
        let mut pairs: Vec<(usize, usize, Vec<f64>)> = Vec::new();
        for left in 0..group.len() {
            for right in left + 1..group.len() {
                let width = candidates[right].len();
                let mut table = vec![0.0_f64; candidates[left].len() * width];
                for (i, left_value) in candidates[left].iter().enumerate() {
                    for (j, right_value) in candidates[right].iter().enumerate() {
                        let mut sum = 0.0_f64;
                        for probe in 0..probes {
                            sum += cache.weights[probe]
                                * dot(
                                    cache.contributions[probe][group[left]][*left_value],
                                    cache.contributions[probe][group[right]][*right_value],
                                );
                        }
                        table[i * width + j] = 2.0 * sum;
                    }
                }
                pairs.push((left, right, table));
            }
        }
        let score = |positions: &[usize]| {
            let mut total = constant;
            let mut trace = trace_rest;
            let mut inflation = inflation_rest;
            for (member, position) in positions.iter().enumerate() {
                total += linear[member][*position];
                trace += traces[member][*position];
                inflation =
                    inflation.max(self.inflation[group[member]][candidates[member][*position]]);
            }
            for (left, right, table) in &pairs {
                total += table[positions[*left] * candidates[*right].len() + positions[*right]];
            }
            trace += cache.joint_trace(|control| {
                group
                    .iter()
                    .position(|&member| member == control)
                    .map_or(values[control], |member| {
                        candidates[member][positions[member]]
                    })
            });
            total + cache.beta * inflation * trace
        };

        let current_positions: Vec<usize> = group
            .iter()
            .enumerate()
            .map(|(member, control)| {
                candidates[member]
                    .iter()
                    .position(|value| *value == values[*control])
                    .unwrap_or(0)
            })
            .collect();
        let current = score(&current_positions);
        let mut ranked: Vec<(f64, Vec<usize>)> = Vec::with_capacity(keep + 1);
        let mut positions = vec![0_usize; group.len()];
        loop {
            *evaluations += 1;
            let value = score(&positions);
            if ranked.len() < keep || ranked.last().is_some_and(|(worst, _)| value < *worst) {
                let combination = positions
                    .iter()
                    .enumerate()
                    .map(|(member, position)| candidates[member][*position])
                    .collect();
                let slot = ranked.partition_point(|(other, _)| *other <= value);
                ranked.insert(slot, (value, combination));
                ranked.truncate(keep);
            }
            let mut member = 0;
            loop {
                if member == group.len() {
                    return GroupRanking { current, ranked };
                }
                positions[member] += 1;
                if positions[member] < candidates[member].len() {
                    break;
                }
                positions[member] = 0;
                member += 1;
            }
        }
    }

    fn trace_sum(&self, control: usize, value: usize) -> f64 {
        let cache = self.cache;
        let mut sum = 0.0_f64;
        for (probe, weight) in cache.covariance_weights.iter().enumerate() {
            sum += weight * cache.covariance[probe][control][value];
        }
        sum
    }
}

/// Best-improvement descent on the exact objective over moves of one or two members of a
/// group by one position in their assessed values. Returns the end point and its `keep`
/// best-scoring neighbors.
#[expect(clippy::too_many_arguments)]
fn exact_polish(
    cache: &LinearCache,
    plan: &Plan,
    space: &SearchSpace,
    groups: &[Vec<usize>],
    target: &PreparedTarget<'_>,
    subset: &ProbeSubset,
    start: &[usize],
    keep: usize,
    evaluations: &mut usize,
) -> Result<(Vec<usize>, Vec<Vec<usize>>)> {
    let mut scratch = cache.scratch()?;
    let mut current = start.to_vec();
    *evaluations += 1;
    let Some(mut current_score) =
        exact_objective(cache, plan, target, subset, &current, &mut scratch)?
    else {
        return Ok((current, Vec::new()));
    };
    let step = |values: &mut Vec<usize>, control: usize, direction: isize| -> bool {
        let candidates = space.values(control);
        let Some(position) = candidates
            .iter()
            .position(|value| *value == values[control])
        else {
            return false;
        };
        match position.checked_add_signed(direction) {
            Some(next) if next < candidates.len() => {
                values[control] = candidates[next];
                true
            }
            _ => false,
        }
    };
    loop {
        let mut moves: Vec<Vec<usize>> = Vec::new();
        for group in groups {
            for (slot, &first) in group.iter().enumerate() {
                for first_direction in [-1, 1] {
                    let mut single = current.clone();
                    if !step(&mut single, first, first_direction) {
                        continue;
                    }
                    for &second in &group[slot + 1..] {
                        for second_direction in [-1, 1] {
                            let mut pair = single.clone();
                            if step(&mut pair, second, second_direction) {
                                moves.push(pair);
                            }
                        }
                    }
                    moves.push(single);
                }
            }
        }
        let mut neighbors: Vec<(f64, Vec<usize>)> = Vec::with_capacity(moves.len());
        for candidate in moves {
            *evaluations += 1;
            if let Some(score) =
                exact_objective(cache, plan, target, subset, &candidate, &mut scratch)?
            {
                neighbors.push((score, candidate));
            }
        }
        neighbors.sort_by(|left, right| left.0.total_cmp(&right.0));
        match neighbors.first() {
            Some((score, _)) if score + 1e-12 < current_score => {
                let (score, candidate) = neighbors.swap_remove(0);
                current_score = score;
                current = candidate;
            }
            _ => {
                neighbors.truncate(keep);
                return Ok((
                    current,
                    neighbors.into_iter().map(|(_, values)| values).collect(),
                ));
            }
        }
    }
}

fn exact_objective(
    cache: &LinearCache,
    plan: &Plan,
    target: &PreparedTarget<'_>,
    subset: &ProbeSubset,
    values: &[usize],
    scratch: &mut crate::linear::RealizationScratch,
) -> Result<Option<f64>> {
    let settings = settings_at(plan, values);
    if cache.beta == 0.0 || cache.model.objective_groups().is_empty() {
        let (gains, exposure) = cache.realize_into(plan, &settings, scratch)?;
        let mut total = 0.0_f64;
        for (slot, index) in subset.indices.iter().enumerate() {
            let probe = &target.probes.probes[*index];
            let pre = scratch
                .look
                .eval(cache.input_xyz(probe.xyz, gains, exposure));
            let prediction = match cache.metric {
                ScoringMetric::LegacyPreClipV1 => pre,
                ScoringMetric::RenderedPostClipV1 => {
                    cache.model.output_pin_for_look(&scratch.look).render(pre)
                }
            };
            let expected = target.target[*index];
            let delta = [
                prediction.j - expected.j,
                prediction.a - expected.a,
                prediction.b - expected.b,
            ];
            total += subset.weights[slot]
                * (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]);
        }
        return Ok(Some(total));
    }
    let realization = cache.realization(plan, &settings)?;
    let mut total = 0.0_f64;
    for (slot, index) in subset.indices.iter().enumerate() {
        let probe = &target.probes.probes[*index];
        let prediction = cache.scored_ucs(&realization, probe.xyz);
        let expected = target.target[*index];
        let delta = [
            prediction.j - expected.j,
            prediction.a - expected.a,
            prediction.b - expected.b,
        ];
        let squared = delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2];
        let Some(trace) = crate::covariance::trace_with(
            &cache.model,
            &realization,
            &settings,
            cache.metric,
            probe.xyz,
        )?
        else {
            return Ok(None);
        };
        total +=
            subset.weights[slot] * squared + cache.beta * subset.covariance_weights[slot] * trace;
    }
    Ok(Some(total))
}

fn dot(left: [f64; 3], right: [f64; 3]) -> f64 {
    left[0] * right[0] + left[1] * right[1] + left[2] * right[2]
}

fn affects(plan: &Plan, control: usize, affect: Affects) -> bool {
    plan.controls[control].affects.contains(&affect)
}

/// Scores only each sim's joint assessed settings points on the assessed probes.
pub fn optimize_scoped(
    models: &[MatchModel],
    target: &PreparedTarget<'_>,
    plan: &Plan,
    options: &MatchOptions,
    domains: &std::collections::BTreeMap<SimKey, AssessedDomain>,
) -> Result<MatchOutcome> {
    if domains.is_empty() {
        return Err(MatchError::NoSims);
    }
    let mut evaluations = 0_usize;
    for model in models {
        if let Some(domain) = domains.get(model.sim()) {
            evaluations = evaluations.saturating_add(domain.check_budget(1)?);
        }
    }
    if evaluations > crate::domain::MAX_ASSESSED_EVALUATIONS {
        return Err(MatchError::AssessedDomainTooLarge {
            combinations: evaluations,
            sims: models.len(),
            budget: crate::domain::MAX_ASSESSED_EVALUATIONS,
        });
    }
    let subset = target.full_subset();
    let mut basis = ResponseCovarianceBasis::default();
    for model in models {
        if let Some(domain) = domains.get(model.sim()) {
            basis.count(model, |id| {
                domain.combinations().iter().any(|settings| {
                    crate::covariance::value_weight(&model.crm, settings, &id.control, &id.value)
                        != 0.0
                })
            });
        }
    }
    let beta = basis.beta(options.beta);
    let mut stats = RunStats {
        sims_considered: models.len(),
        supported_probes: target.supported.len(),
        probe_subset: subset.indices.len(),
        exact_evaluations: evaluations,
        ..RunStats::default()
    };
    let mut scored: Vec<Suggestion> = Vec::with_capacity(evaluations);
    for model in models {
        let Some(domain) = domains.get(model.sim()) else {
            continue;
        };
        stats.sims_kept += 1;
        let cache = LinearCache::new(model, plan, target, &plan.default, &subset, beta)?;
        let weight_basis = model.weight_basis_counts(target);
        for settings in domain.combinations() {
            let exact = exact_score(&cache, target, plan, &subset, settings, beta)?;
            if !exact.rankable {
                continue;
            }
            let output = target.optional_output_context(model, settings)?;
            scored.push(Suggestion {
                sim: model.sim().clone(),
                response_covariance_absence: model.response_covariance_absence(settings),
                response_covariance_basis: basis,
                settings: settings.clone(),
                objective: exact.objective,
                median_delta_e: quantile(&exact.deltas, 0.5),
                p95_delta_e: quantile(&exact.deltas, 0.95),
                max_delta_e: exact.deltas.last().copied().unwrap_or(0.0),
                sigma_band: exact.band(),
                weight_basis,
                metric: target.metric(),
                output,
            });
        }
    }
    ranked_outcome(scored, options, stats)
}

fn exact_probe_score(
    model: &MatchModel,
    target: &PreparedTarget<'_>,
    settings: &Settings,
    subset: &ProbeSubset,
) -> Result<f64> {
    let realization = model.realize(settings)?;
    let mut total = 0.0_f64;
    for (index, weight) in subset.indices.iter().zip(&subset.weights) {
        let probe = &target.probes.probes[*index];
        let prediction = model
            .scored_ucs(target.metric(), &realization, probe.xyz)
            .to_array();
        let expected = target.target[*index].to_array();
        let delta = [
            prediction[0] - expected[0],
            prediction[1] - expected[1],
            prediction[2] - expected[2],
        ];
        total += weight * (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]);
    }
    Ok(total)
}

/// The prune stage of docs/04 §3 step 1: every sim at its defaults, with the
/// best assessed exposure and white-balance values found by 1-D sweeps on a coarse subset.
fn prune_sim(
    model: &MatchModel,
    plan: &Plan,
    space: &SearchSpace,
    target: &PreparedTarget<'_>,
    subset: &ProbeSubset,
    coarse: &ProbeSubset,
    stats: &mut RunStats,
) -> Result<f64> {
    let mut settings = plan.default.clone();
    for control in plan.stage_controls() {
        if !(affects(plan, control, Affects::Exposure) || affects(plan, control, Affects::Wb)) {
            continue;
        }
        let mut best_value = plan.value_index(control, &settings);
        stats.exact_evaluations += 1;
        let mut best_score = exact_probe_score(model, target, &settings, coarse)?;
        for &value in space.values(control) {
            if value == best_value {
                continue;
            }
            let candidate = plan.candidate(&settings, control, value);
            stats.exact_evaluations += 1;
            let score = exact_probe_score(model, target, &candidate, coarse)?;
            if score < best_score {
                best_score = score;
                best_value = value;
            }
        }
        plan.set(control, best_value, &mut settings);
    }
    stats.exact_evaluations += 1;
    exact_probe_score(model, target, &settings, subset)
}

fn coarse_subset(target: &PreparedTarget<'_>, count: usize) -> ProbeSubset {
    let count = count.max(1).min(target.supported.len());
    let stride = target.supported.len() as f64 / count as f64;
    let mut indices = Vec::with_capacity(count);
    for slot in 0..count {
        let position = (((slot as f64 + 0.5) * stride) as usize).min(target.supported.len() - 1);
        let index = target.supported[position];
        if !indices.contains(&index) {
            indices.push(index);
        }
    }
    let weights = indices.iter().map(|index| target.weight[*index]).collect();
    let covariance_weights = indices
        .iter()
        .map(|index| target.covariance_weight[*index])
        .collect();
    ProbeSubset {
        indices,
        weights,
        covariance_weights,
    }
}

struct ExactScore {
    objective: f64,
    rankable: bool,
    deltas: Vec<f64>,
    traces: Vec<Option<f64>>,
}

impl ExactScore {
    fn band(&self) -> Option<f64> {
        if self.traces.is_empty() || self.traces.iter().any(Option::is_none) {
            return None;
        }
        Some(
            self.traces
                .iter()
                .map(|trace| trace.unwrap_or(0.0).max(0.0).sqrt())
                .sum::<f64>()
                / self.traces.len() as f64,
        )
    }
}

fn exact_score(
    cache: &LinearCache,
    target: &PreparedTarget<'_>,
    plan: &Plan,
    subset: &ProbeSubset,
    settings: &Settings,
    beta: f64,
) -> Result<ExactScore> {
    let mut scratch = cache.scratch()?;
    let mut objective = 0.0_f64;
    let mut deltas = Vec::with_capacity(subset.indices.len());
    let mut traces = Vec::with_capacity(subset.indices.len());
    let use_scratch = beta == 0.0 || cache.model.objective_groups().is_empty();
    let realization = if use_scratch {
        None
    } else {
        Some(cache.realization(plan, settings)?)
    };
    let (gains, exposure) = if use_scratch {
        cache.realize_into(plan, settings, &mut scratch)?
    } else {
        ([0.0; 3], 0.0)
    };
    for (slot, index) in subset.indices.iter().enumerate() {
        let probe = &target.probes.probes[*index];
        let prediction = if use_scratch {
            let pre = scratch
                .look
                .eval(cache.input_xyz(probe.xyz, gains, exposure));
            match cache.metric {
                ScoringMetric::LegacyPreClipV1 => pre,
                ScoringMetric::RenderedPostClipV1 => {
                    cache.model.output_pin_for_look(&scratch.look).render(pre)
                }
            }
        } else {
            cache.scored_ucs(realization.as_ref().expect("realization"), probe.xyz)
        };
        let expected = target.target[*index];
        let delta = [
            prediction.j - expected.j,
            prediction.a - expected.a,
            prediction.b - expected.b,
        ];
        let delta_e = (delta[0] * delta[0] + delta[1] * delta[1] + delta[2] * delta[2]).sqrt();
        let trace = if use_scratch {
            Some((0.0, 0.0))
        } else {
            crate::covariance::trace_with_band(
                &cache.model,
                realization.as_ref().expect("realization"),
                settings,
                cache.metric,
                probe.xyz,
            )?
        };
        objective += subset.weights[slot] * delta_e * delta_e;
        if let Some((trace, _)) = trace {
            objective += beta * subset.covariance_weights[slot] * trace;
        }
        deltas.push(delta_e);
        traces.push(trace.map(|(_, band)| band));
    }
    deltas.sort_by(f64::total_cmp);
    let rankable = beta == 0.0 || traces.iter().all(Option::is_some);
    if use_scratch && !cache.model.groups.is_empty() {
        let realization = cache.realization(plan, settings)?;
        for (trace, index) in traces.iter_mut().zip(&subset.indices) {
            *trace = crate::covariance::trace_with_band(
                &cache.model,
                &realization,
                settings,
                cache.metric,
                target.probes.probes[*index].xyz,
            )?
            .map(|(_, band)| band);
        }
    }
    Ok(ExactScore {
        objective,
        rankable,
        deltas,
        traces,
    })
}

pub(crate) fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let position = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lower = position.floor() as usize;
    let upper = position.ceil() as usize;
    if lower == upper {
        sorted[lower]
    } else {
        let fraction = position - lower as f64;
        sorted[lower] * (1.0 - fraction) + sorted[upper] * fraction
    }
}
