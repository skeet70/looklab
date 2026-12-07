// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;
use looklab_schema::BodyRealizationId;
use looklab_upload::{BodyId, LookSlug};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SharedCapture(pub [u8; 16]);

pub struct SharedWeightImage<'a> {
    pub image: WeightImage,
    pub subject: &'a BodyRealizationId,
    pub family: &'a LookSlug,
    pub shared_contributor: EffectiveContributorId,
    pub capture: Option<SharedCapture>,
    pub shadow_evidence: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SharedWeightStage {
    Native,
    Published,
}

pub struct SharedImageWeight {
    pub weight: ImageWeight,
    pub pooled_cap: bool,
}

pub fn weight_shared(
    params: &TrustParams,
    images: &[SharedWeightImage<'_>],
    anchors: &BTreeMap<LookSlug, BTreeMap<Region, f64>>,
    stage: SharedWeightStage,
) -> Result<Vec<SharedImageWeight>> {
    let mut credentials = BTreeMap::new();
    for row in images.iter() {
        credentials
            .entry(row.shared_contributor)
            .or_insert_with(BTreeSet::new)
            .insert(row.image.credential);
    }
    let merged: BTreeSet<_> = credentials
        .into_values()
        .filter(|group| group.len() > 1)
        .flatten()
        .collect();
    let shadow = if merged.is_empty() {
        BTreeMap::new()
    } else {
        let separate: Vec<_> = images
            .iter()
            .map(|row| {
                let mut image = row.image.clone();
                image.contributor = image.credential.into();
                image.evidence = row.shadow_evidence;
                SharedWeightImage {
                    shared_contributor: image.contributor,
                    image,
                    ..*row
                }
            })
            .collect();
        shared_weights(params, &separate, anchors, stage, &BTreeMap::new())?
            .into_iter()
            .map(|row| (row.weight.id, row.weight.total))
            .collect()
    };
    let bounds = images
        .iter()
        .filter(|row| merged.contains(&row.image.credential))
        .map(|row| {
            (
                row.image.id.clone(),
                shadow.get(&row.image.id).copied().unwrap_or(0.0),
            )
        })
        .collect();
    shared_weights(params, images, anchors, stage, &bounds)
}

struct Row<'a> {
    input: &'a SharedWeightImage<'a>,
    duplicates: usize,
    factors: BTreeMap<Region, f64>,
    total: f64,
    pooled_cap: bool,
}

impl Row<'_> {
    fn reduce(&mut self, factor: f64, pooled: bool) -> bool {
        if self.total <= 0.0 || factor >= 1.0 - CAP_TOLERANCE {
            return false;
        }
        self.total *= factor;
        for weight in self.factors.values_mut() {
            *weight *= factor;
        }
        self.pooled_cap |= pooled;
        true
    }
}

#[derive(Default)]
struct Block<'a> {
    rows: Vec<usize>,
    by_contributor: BTreeMap<EffectiveContributorId, Vec<usize>>,
    subjects: BTreeSet<&'a BodyRealizationId>,
}

impl<'a> Block<'a> {
    fn add(&mut self, index: usize, row: &Row<'a>) {
        self.rows.push(index);
        self.by_contributor
            .entry(row.input.shared_contributor)
            .or_default()
            .push(index);
        self.subjects.insert(row.input.subject);
    }

    fn limit_contributors(&self, rows: &mut [Row<'_>], share: f64, anchor: f64) -> bool {
        if share >= 1.0 {
            return false;
        }
        let mut changed = false;
        let totals: Vec<_> = self
            .by_contributor
            .iter()
            .map(|(&id, indices)| (id, indices.iter().map(|&index| rows[index].total).sum()))
            .collect();
        let targets = water_fill(&totals, anchor, share);
        for ((indices, (_, total)), target) in self.by_contributor.values().zip(totals).zip(targets)
        {
            let mut excess = total - target;
            for &index in indices {
                if excess <= total * CAP_TOLERANCE {
                    break;
                }
                let row = &mut rows[index];
                if row.total == 0.0 {
                    continue;
                }
                let take = excess.min(row.total);
                changed |= row.reduce((row.total - take) / row.total, self.subjects.len() > 1);
                excess -= take;
            }
        }
        changed
    }

    fn limit_new_group(&self, rows: &mut [Row<'_>], ratio: f64) -> bool {
        let (mut trusted, mut new, mut trusted_present) = (0.0, 0.0, false);
        for &index in &self.rows {
            let row = &rows[index];
            if row.input.image.standing == Standing::New {
                new += row.total;
            } else {
                trusted += row.total;
                trusted_present |= row.input.image.evidence > 0.0;
            }
        }
        let mut changed = false;
        if trusted_present && new > 0.0 {
            let factor = ratio * trusted / new;
            for &index in &self.rows {
                let row = &mut rows[index];
                if row.input.image.standing == Standing::New {
                    changed |= row.reduce(factor, self.subjects.len() > 1);
                }
            }
        }
        changed
    }

    fn limit_new_regions(
        &self,
        rows: &mut [Row<'_>],
        ratio: f64,
        anchors: Option<&BTreeMap<Region, f64>>,
    ) -> bool {
        let mut totals: BTreeMap<_, _> = anchors
            .into_iter()
            .flatten()
            .map(|(&region, &weight)| (region, (weight, 0.0, weight > 0.0)))
            .collect();
        for &index in &self.rows {
            let row = &rows[index];
            for (&region, &weight) in &row.factors {
                let (trusted, new, trusted_present) = totals.entry(region).or_default();
                if row.input.image.standing == Standing::New {
                    *new += weight;
                } else {
                    *trusted += weight;
                    *trusted_present |= row.input.image.evidence > 0.0;
                }
            }
        }
        let mut reduced = false;
        for &index in &self.rows {
            let row = &mut rows[index];
            if row.input.image.standing != Standing::New {
                continue;
            }
            let mut changed = false;
            for (region, weight) in &mut row.factors {
                let (trusted, new, trusted_present) = totals[region];
                if !trusted_present || *weight <= 0.0 {
                    continue;
                }
                let factor = ratio * trusted / new;
                if factor < 1.0 - CAP_TOLERANCE {
                    *weight *= factor;
                    changed = true;
                }
            }
            if changed {
                row.total = row.factors.values().sum();
                row.pooled_cap |= self.subjects.len() > 1;
                reduced = true;
            }
        }
        reduced
    }
}

fn limit_shared_captures(
    rows: &[Row<'_>],
    groups: impl IntoIterator<Item = Vec<usize>>,
    scales: &mut [f64],
) {
    for indices in groups {
        let first = rows[indices[0]].input.subject;
        if indices
            .iter()
            .all(|&index| rows[index].input.subject == first)
        {
            continue;
        }
        let (total, ceiling) = indices.iter().fold((0.0, 0.0_f64), |(sum, max), &index| {
            let weight = rows[index].total;
            (sum + weight, max.max(weight))
        });
        if total > ceiling {
            let factor = ceiling / total;
            for index in indices {
                scales[index] = scales[index].min(factor);
            }
        }
    }
}

fn shared_weights<'a>(
    params: &TrustParams,
    inputs: &'a [SharedWeightImage<'a>],
    anchors: &BTreeMap<LookSlug, BTreeMap<Region, f64>>,
    stage: SharedWeightStage,
    serial_bounds: &BTreeMap<ImageRef, f64>,
) -> Result<Vec<SharedImageWeight>> {
    let mut subjects: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for input in inputs {
        if matches!(input.image.intent, Intent::Card(_))
            || (stage == SharedWeightStage::Native && input.image.intent != Intent::Native)
        {
            continue;
        }
        subjects.entry(input.subject).or_default().push(input);
    }
    let mut rows = Vec::new();
    for inputs in subjects.into_values() {
        let by_id: BTreeMap<_, _> = inputs.iter().map(|row| (&row.image.id, *row)).collect();
        let prepared = prepare(
            params,
            inputs.iter().map(|row| &row.image),
            PrepareChannel::Shared,
            None,
        );
        for entry in prepared.working {
            let input = by_id[&entry.image.id];
            let total = entry.raw * entry.merge_factor;
            let mut row = Row {
                input,
                total,
                duplicates: entry.duplicates,
                factors: entry
                    .image
                    .coverage
                    .iter()
                    .map(|(region, share)| (region, total * share))
                    .collect(),
                pooled_cap: false,
            };
            if let Some(&ceiling) = serial_bounds.get(&entry.image.id) {
                row.reduce(ceiling / total, true);
            }
            rows.push(row);
        }
    }
    rows.sort_by(|left, right| {
        let (left, right) = (&left.input.image, &right.input.image);
        left.standing
            .cmp(&right.standing)
            .then_with(|| left.credential.cmp(&right.credential))
            .then_with(|| left.capture.cmp(&right.capture))
            .then_with(|| left.id.cmp(&right.id))
    });
    let mut bodies: BTreeMap<&BodyId, Block<'_>> = BTreeMap::new();
    let mut families: BTreeMap<&LookSlug, Block<'_>> = BTreeMap::new();
    let mut body_captures: BTreeMap<_, Vec<_>> = BTreeMap::new();
    let mut family_captures: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (index, row) in rows.iter().enumerate() {
        let input = row.input;
        bodies
            .entry(&input.subject.body)
            .or_default()
            .add(index, row);
        if stage == SharedWeightStage::Native {
            families.entry(input.family).or_default().add(index, row);
        }
        if let Some(capture) = input.capture {
            let key = (&input.subject.body, input.shared_contributor, capture);
            body_captures.entry(key).or_default().push(index);
            if stage == SharedWeightStage::Native {
                family_captures
                    .entry((input.family, key))
                    .or_default()
                    .push(index);
            }
        }
    }
    if !body_captures.is_empty() {
        let mut scales = vec![1.0; rows.len()];
        limit_shared_captures(
            &rows,
            body_captures
                .into_values()
                .chain(family_captures.into_values()),
            &mut scales,
        );
        for (row, factor) in rows.iter_mut().zip(scales) {
            row.reduce(factor, true);
        }
    }
    let ratio = gamma_ratio(params);
    for iteration in 0..MAX_CAP_ITERATIONS {
        let mut changed = false;
        for body in bodies.values() {
            changed |= body.limit_contributors(
                &mut rows,
                body_contributor_cap(params, body.by_contributor.len()),
                0.0,
            );
            changed |= body.limit_new_group(&mut rows, ratio);
        }
        for (family, block) in &families {
            let anchor = anchors.get(*family);
            changed |= block.limit_contributors(
                &mut rows,
                look_contributor_cap(params, block.by_contributor.len()),
                anchor.into_iter().flat_map(|values| values.values()).sum(),
            );
            changed |= block.limit_new_regions(&mut rows, ratio, anchor);
        }
        if !changed {
            break;
        }
        if iteration + 1 == MAX_CAP_ITERATIONS {
            return Err(TrustError::SharedWeightCapsNotConverged);
        }
    }
    Ok(rows
        .into_iter()
        .map(|row| SharedImageWeight {
            weight: ImageWeight {
                id: row.input.image.id.clone(),
                credential: row.input.image.credential,
                contributor: row.input.shared_contributor,
                raw: row.input.image.raw_weight(params),
                per_region: row.factors,
                total: row.total,
                duplicates: row.duplicates,
            },
            pooled_cap: row.pooled_cap,
        })
        .collect())
}
