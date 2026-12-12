// SPDX-License-Identifier: AGPL-3.0-or-later
//! Conditional native firmware estimates for one realization at fixed family and calibration pins.
//! Numerical rank, conditional estimator covariance and independent prediction are distinct.

use super::*;
use crate::firmware_information::{ContrastRank, DataDesign};
use looklab_model::domain_penalty::PenaltyDerivatives;
use looklab_model::realization::ResponseParamId;

mod heldout;
mod support;
pub use heldout::{HeldoutDifferential, UpstreamIndependence};
use support::{Cell, MatchedSupport, TrainingSupport, training_support};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub struct LocalFirmwareScope {
    pub target: FamilyTargetId,
    pub realization: BodyRealizationId,
}

#[derive(Clone, Debug)]
pub struct LocalFirmwareEligibility {
    pub scope: LocalFirmwareScope,
    pub reference: Option<FirmwareId>,
    pub firmware: BTreeSet<FirmwareId>,
    pub native_capture_counts: BTreeMap<FirmwareId, usize>,
    pub report: LocalFirmwareReport,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LocalFirmwareReport {
    pub scope: LocalFirmwareScope,
    pub reference: Option<FirmwareId>,
    pub entries: Vec<LocalFirmwareEntry>,
    /// Conditional on the exact family and body calibration pins, not their uncertainty.
    pub covariance: Option<ConditionalFirmwareCovariance>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LocalFirmwareEntry {
    pub firmware: FirmwareId,
    pub offset: Option<[f64; 2]>,
    pub status: FirmwareEstimateStatus,
    #[serde(default)]
    pub offered_native_images: usize,
    #[serde(default)]
    pub eligible_training_units: usize,
    #[serde(default)]
    pub eligible_native_captures: usize,
    #[serde(default)]
    pub retained_native_rows: usize,
    /// Units holding this version's photos and another version's too; they vote in neither arm.
    #[serde(default)]
    pub shared_training_units: usize,
    pub matched_training_units: [usize; 2],
    pub rank: Option<ContrastRank>,
    /// Full rank obtained only by fixing active nuisance inequality coordinates is not evidence.
    pub boundary_dependent_rank: bool,
    pub precision: PrecisionStatus,
    pub heldout: Option<HeldoutDifferential>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareEstimateStatus {
    UnknownFirmware,
    StructuralReference,
    MissingReference,
    /// Excluded by the earlier two-unit rule; read from stored reports only.
    InsufficientTrainingSupport,
    NativeEndpointUncertified,
    DataInformationBudgetUnavailable,
    DataInformationUnavailable,
    DataRankDeficient,
    ConditionalPredictiveOffset,
    /// Estimated under the firmware prior with matched support below the two-unit rule.
    MatchedSupportBelowRule,
    /// The version's native rows carried no weight in the fit.
    NoRowWeight,
    /// The version has no native training capture, so it has no free arm.
    NoFreeArm,
}

impl LocalFirmwareReport {
    /// The report as typed firmware arms (docs/02 §4.2); `None` when the table cannot publish.
    pub fn arms(&self) -> Option<Vec<(FirmwareId, FirmwareArm)>> {
        use looklab_schema::NotEstimatedReason;
        let mut arms = Vec::new();
        for entry in &self.entries {
            match entry.status {
                FirmwareEstimateStatus::UnknownFirmware => continue,
                FirmwareEstimateStatus::MissingReference
                | FirmwareEstimateStatus::NativeEndpointUncertified
                | FirmwareEstimateStatus::InsufficientTrainingSupport => return None,
                FirmwareEstimateStatus::StructuralReference => {
                    arms.push((entry.firmware.clone(), FirmwareArm::Reference));
                    continue;
                }
                FirmwareEstimateStatus::NoRowWeight | FirmwareEstimateStatus::NoFreeArm => {
                    let reason = if entry.status == FirmwareEstimateStatus::NoRowWeight {
                        NotEstimatedReason::NoRowWeight
                    } else {
                        NotEstimatedReason::NoFreeArm
                    };
                    arms.push((entry.firmware.clone(), FirmwareArm::NotEstimated(reason)));
                    continue;
                }
                _ => {}
            }
            arms.push((
                entry.firmware.clone(),
                FirmwareArm::Estimated {
                    offset: entry.offset?,
                    evidence: entry.evidence(entry.retained_native_rows as u64),
                },
            ));
        }
        arms.iter()
            .any(|(_, arm)| *arm == FirmwareArm::Reference)
            .then_some(arms)
    }
}

impl LocalFirmwareEntry {
    /// What the unit, matched-support and rank rules found for an estimated arm, on either fit
    /// path (docs/02 §4.2). A status that records no comparison reads as not evaluated. When
    /// several reasons apply, the most basic obstacle is named: a shared unit, then a single
    /// unit, then no matched support, then rank.
    pub(super) fn evidence(&self, retained_rows: u64) -> looklab_schema::FirmwareEvidence {
        use looklab_schema::{
            EvidenceConditioning, FirmwareEvidence, NotResolvedReason, TrainingIdentification,
        };
        let units = if self.eligible_training_units == 0 && self.shared_training_units > 0 {
            Some(NotResolvedReason::SharedUnit)
        } else if self.eligible_training_units < 2 {
            Some(NotResolvedReason::SingleUnit)
        } else {
            None
        };
        let not_resolved = |reason| TrainingIdentification::NotResolved { reason };
        let (identification, evaluated) = match self.status {
            FirmwareEstimateStatus::ConditionalPredictiveOffset => {
                (TrainingIdentification::Resolved, true)
            }
            FirmwareEstimateStatus::MatchedSupportBelowRule => (
                not_resolved(units.unwrap_or(NotResolvedReason::NoMatchedSupport)),
                true,
            ),
            FirmwareEstimateStatus::DataRankDeficient => {
                (not_resolved(NotResolvedReason::RankDeficient), true)
            }
            _ => (
                not_resolved(units.unwrap_or(NotResolvedReason::NotEvaluated)),
                false,
            ),
        };
        let count = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        FirmwareEvidence {
            native_units: count(self.eligible_training_units),
            retained_rows,
            matched_units: evaluated.then(|| self.matched_training_units.map(count)),
            rank: self.rank.as_ref().map(|rank| count(rank.rank)),
            conditioned_on: evaluated.then_some(EvidenceConditioning::EndpointLookHeld),
            training_identification: identification,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrecisionStatus {
    /// No rendered precision target has been declared. A small prior or covariance is not one.
    NotAssessed,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FirmwareCovarianceCoordinate {
    Clip,
    Response(ResponseParamId),
    Tone(FirmwareId),
    LogGain(FirmwareId),
    LogNoise(ContributorId),
}

/// Joint conditional estimator covariance, with capture nuisance coordinates marginalized.
/// Sampling and prior terms are kept separate; neither establishes practical precision or
/// independent firmware contrast. Entries are square row-major in `coordinates` order.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ConditionalFirmwareCovariance {
    pub coordinates: Vec<FirmwareCovarianceCoordinate>,
    pub clusters: usize,
    pub sampling: Vec<f64>,
    pub prior: Vec<f64>,
    pub band_factor: looklab_model::file::BandFactor,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(super) struct LocalFirmwareState {
    pub(super) reference: Option<FirmwareId>,
    pub(super) offsets: BTreeMap<FirmwareId, [f64; 2]>,
}

impl LocalFirmwareState {
    pub(super) fn free_keys(
        &self,
        realization: &RealizationData,
        active: &[usize],
    ) -> Vec<FirmwareId> {
        self.offsets
            .keys()
            .filter(|key| {
                Some(*key) != self.reference.as_ref()
                    && active.iter().any(|&index| {
                        let tag = &realization.images[index];
                        tag.image.intent == ImageIntent::Native && &tag.firmware == *key
                    })
            })
            .cloned()
            .collect()
    }
}

pub(super) fn initial_local_state(
    realization: &RealizationData,
    body_state: &BodyState,
    options: &HierOptions,
    resumed: &BTreeMap<FamilyFirmwareId, [f64; 2]>,
) -> Result<LocalFirmwareState> {
    let training = training_support(realization, body_state, options)?;
    Ok(select_local(realization, &training, options, resumed))
}

fn select_local(
    realization: &RealizationData,
    training: &TrainingSupport,
    options: &HierOptions,
    resumed: &BTreeMap<FamilyFirmwareId, [f64; 2]>,
) -> LocalFirmwareState {
    let counts = training.capture_counts();
    let reference = options
        .firmware_references
        .get(&realization.id)
        .cloned()
        .or_else(|| {
            counts
                .iter()
                .max_by(|(a, n), (b, m)| n.cmp(m).then_with(|| b.cmp(a)))
                .map(|(key, _)| key.clone())
        });
    let mut offsets = BTreeMap::new();
    if let Some(reference) = &reference {
        // The recorded reference stays the structural zero while any row holds it, with or
        // without a training row here (docs/02 §4.2). Every other version with native training
        // captures enters with a free arm under the firmware prior; the matched-support and rank
        // rules gate claims, not use.
        offsets.insert(reference.clone(), [0.0; 2]);
        for key in counts.keys().filter(|key| *key != reference) {
            offsets.insert(
                key.clone(),
                resumed
                    .get(&realization.firmware_key(key))
                    .copied()
                    .unwrap_or([0.0; 2]),
            );
        }
    }
    LocalFirmwareState { reference, offsets }
}

/// Native input-only eligibility, evaluated at the fixed body pin before final arm weighting.
pub fn eligible_local_firmware(
    input: &HierInput,
    options: &HierOptions,
) -> Result<LocalFirmwareEligibility> {
    let [body] = input.bodies.as_slice() else {
        return Err(info_error("expected one conditional body"));
    };
    let [realization] = body.realizations.as_slice() else {
        return Err(info_error("expected one conditional realization"));
    };
    let scope = LocalFirmwareScope {
        target: realization.target.clone(),
        realization: realization.id.clone(),
    };
    if !options.body_pin.fixed()
        || options.local_firmware.len() != 1
        || !options.local_firmware.contains(&scope)
    {
        return Err(info_error(
            "eligibility requires exact local scope and fixed body pin",
        ));
    }
    validate(input)?;
    let mut body_states = vec![BodyState::initial(body)];
    apply_body_pin(input, options, &mut body_states)?;
    let training = training_support(realization, &body_states[0], options)?;
    let local = select_local(realization, &training, options, &BTreeMap::new());
    Ok(LocalFirmwareEligibility {
        scope,
        reference: local.reference.clone(),
        firmware: local.offsets.keys().cloned().collect(),
        native_capture_counts: training.capture_counts(),
        report: initial_report(realization, &training, &local),
    })
}

fn initial_report(
    realization: &RealizationData,
    training: &TrainingSupport,
    local: &LocalFirmwareState,
) -> LocalFirmwareReport {
    let mut offered = BTreeMap::new();
    if let Some(reference) = &local.reference {
        offered.insert(reference.clone(), 0);
    }
    for tag in &realization.images {
        let n = offered.entry(tag.firmware.clone()).or_insert(0);
        if tag.image.intent == ImageIntent::Native {
            *n += 1;
        }
    }
    let units = training.counts();
    let captures = training.capture_counts();
    let shared = training.shared_counts();
    let entries = offered
        .into_iter()
        .map(|(firmware, offered_native_images)| {
            let status = if firmware
                .version
                .as_str()
                .split('.')
                .all(|part| part.bytes().all(|c| c == b'0'))
            {
                FirmwareEstimateStatus::UnknownFirmware
            } else if local.reference.is_none() {
                FirmwareEstimateStatus::MissingReference
            } else if local.offsets.contains_key(&firmware) {
                FirmwareEstimateStatus::NativeEndpointUncertified
            } else {
                FirmwareEstimateStatus::NoFreeArm
            };
            LocalFirmwareEntry {
                eligible_training_units: units.get(&firmware).copied().unwrap_or(0),
                eligible_native_captures: captures.get(&firmware).copied().unwrap_or(0),
                shared_training_units: shared.get(&firmware).copied().unwrap_or(0),
                firmware,
                offset: None,
                status,
                offered_native_images,
                retained_native_rows: 0,
                matched_training_units: [0; 2],
                rank: None,
                boundary_dependent_rank: false,
                precision: PrecisionStatus::NotAssessed,
                heldout: None,
            }
        })
        .collect();
    LocalFirmwareReport {
        scope: LocalFirmwareScope {
            target: realization.target.clone(),
            realization: realization.id.clone(),
        },
        reference: local.reference.clone(),
        entries,
        covariance: None,
    }
}

pub(super) struct FirmwareDataRow<'a> {
    pub sample: &'a Sample,
    pub image_index: usize,
    pub contributor: usize,
    pub log_sigma: f64,
    pub profile_noise: bool,
    pub residual: [f64; 3],
    pub derivatives: &'a [(u32, [f64; 3], [f64; DOMAIN_AXES])],
    pub penalty: Option<&'a PenaltyDerivatives>,
}

pub(super) trait FirmwareDataSink {
    fn observe(&mut self, row: FirmwareDataRow<'_>) -> Result<()>;
}

fn info_error(message: &'static str) -> FitError {
    FitError::Hierarchy(format!("conditional firmware data information: {message}"))
}

// Compress each cell's capture-local factor before embedding it in the full gauge tangent.
struct ImageDesign {
    slots: Vec<usize>,
    design: DataDesign,
    row: Vec<f64>,
}

#[derive(Default)]
struct CellDesign {
    images: BTreeMap<usize, ImageDesign>,
    units: [BTreeSet<crate::HoldoutGroupId>; 2],
}

struct MatchedDesign {
    support: MatchedSupport,
    cells: BTreeMap<Cell, CellDesign>,
}

impl MatchedDesign {
    fn new(support: MatchedSupport) -> Self {
        Self {
            support,
            cells: BTreeMap::new(),
        }
    }
    fn retain_informative(&mut self) -> [usize; 2] {
        self.cells
            .retain(|_, cell| cell.units.iter().all(|units| !units.is_empty()));
        self.support.cells.retain(|key, matched| {
            let Some(cell) = self.cells.get(key) else {
                return false;
            };
            matched.units[0].retain(|unit| cell.units[0].contains(unit));
            matched.units[1].retain(|unit| cell.units[1].contains(unit));
            true
        });
        self.support.counts()
    }
    fn reduce(&self, n: usize) -> Result<DataDesign> {
        let mut design = DataDesign::new(n);
        for cell in self.cells.values() {
            for image in cell.images.values() {
                design
                    .merge(&image.design, &image.slots)
                    .map_err(info_error)?;
            }
        }
        Ok(design)
    }
}

struct DataPass<'a> {
    realization: &'a RealizationData,
    reference: &'a FirmwareId,
    nu: f64,
    units: Vec<f64>,
    noise: Vec<Option<usize>>,
    image_slots: BTreeMap<usize, Vec<usize>>,
    matches: BTreeMap<FirmwareId, MatchedDesign>,
    active_firmware: BTreeSet<FirmwareId>,
    bread: Vec<f64>,
    scores: BTreeMap<crate::HoldoutGroupId, Vec<f64>>,
    groups_complete: bool,
    scratch: Vec<(usize, [f64; 4])>,
}

impl FirmwareDataSink for DataPass<'_> {
    fn observe(&mut self, row: FirmwareDataRow<'_>) -> Result<()> {
        let tag = &self.realization.images[row.image_index];
        let sigma = libm::exp(row.log_sigma);
        let free_scale = row.profile_noise && self.noise[row.contributor].is_some();
        let info = match row.sample.observation.slab() {
            Some(slab) => slab.data_information(row.residual, sigma, self.nu, free_scale),
            None => {
                crate::observation::point_data_information(row.residual, sigma, self.nu, free_scale)
            }
        }
        .ok_or_else(|| info_error("invalid observed likelihood"))?;
        self.active_firmware.insert(tag.firmware.clone());
        self.scratch.clear();
        for &(slot, d, _) in row.derivatives {
            self.scratch.push((slot as usize, [d[0], d[1], d[2], 0.0]));
        }
        if row.profile_noise
            && let Some(slot) = self.noise[row.contributor]
        {
            self.scratch.push((slot, [0.0, 0.0, 0.0, 1.0]));
        }
        let n = self.units.len();
        let weight = row.sample.weight;
        // Exact cluster score of the actual event/point likelihood. Barrier and priors
        // do not contribute artificial observations to the meat or to the rank design.
        if let Some(unit) = tag.image.holdout_group {
            let score = self.scores.entry(unit).or_insert_with(|| vec![0.0; n]);
            for &(slot, d) in &self.scratch {
                score[slot] += weight * crate::solve::dot(&info.score, &d);
            }
        } else {
            self.groups_complete = false;
        }
        for factor in info.factor {
            for (i, &(left, d)) in self.scratch.iter().enumerate() {
                let l = crate::solve::dot(&factor, &d);
                for &(right, e) in &self.scratch[i..] {
                    let value = weight * l * crate::solve::dot(&factor, &e);
                    self.bread[left * n + right] += value;
                    if left != right {
                        self.bread[right * n + left] += value;
                    }
                }
            }
        }
        if let Some(penalty) = row.penalty {
            for (i, &(left, _, axis)) in row.derivatives.iter().enumerate() {
                for &(right, _, other) in &row.derivatives[i..] {
                    let mut v = 0.0;
                    for (a, x) in axis.iter().enumerate() {
                        for (b, y) in other.iter().enumerate() {
                            v += x * penalty.gn_hessian[a][b] * y;
                        }
                    }
                    let (l, r) = (left as usize, right as usize);
                    self.bread[l * n + r] += weight * v;
                    if l != r {
                        self.bread[r * n + l] += weight * v;
                    }
                }
            }
        }
        let Some(unit) = tag.image.holdout_group else {
            return Ok(());
        };
        let sqrt_weight = libm::sqrt(weight);
        for (other, matched) in &mut self.matches {
            let arm = if &tag.firmware == self.reference {
                0
            } else if &tag.firmware == other {
                1
            } else {
                continue;
            };
            let Some(key) = matched.support.cell_for(tag, row.sample.rgb) else {
                continue;
            };
            if !matched.cells.contains_key(key) {
                matched.cells.insert(key.clone(), CellDesign::default());
            }
            let cell = matched.cells.get_mut(key).expect("matched cell");
            let image = cell.images.entry(row.image_index).or_insert_with(|| {
                let slots = self.image_slots[&row.image_index].clone();
                let n = slots.len();
                ImageDesign {
                    slots,
                    design: DataDesign::new(n),
                    row: vec![0.0; n],
                }
            });
            for factor in info.factor {
                image.row.fill(0.0);
                for &(slot, d) in &self.scratch {
                    let local = image
                        .slots
                        .binary_search(&slot)
                        .map_err(|_| info_error("missing active coordinate"))?;
                    image.row[local] =
                        sqrt_weight * self.units[slot] * crate::solve::dot(&factor, &d);
                }
                image.design.append(&image.row).map_err(info_error)?;
            }
            if row.sample.informative
                && info.factor.iter().any(|f| f[..3].iter().any(|x| *x != 0.0))
            {
                cell.units[arm].insert(unit);
            }
        }
        Ok(())
    }
}

// Construct an ordinary orthonormal basis of the scaled equality tangent. Firmware
// pairs are not constrained by gauge rows; keep those coordinates as exact unit vectors.
fn tangent_basis(
    n: usize,
    constraints: &[Vec<(usize, f64)>],
    units: &[f64],
    held: &[bool],
) -> Result<Vec<Vec<f64>>> {
    let rows: Vec<_> = constraints
        .iter()
        .map(|row| {
            row.iter()
                .filter(|(i, _)| !held[*i])
                .map(|&(i, v)| (i, v * units[i]))
                .collect()
        })
        .collect();
    let gauge = crate::fit::ExposureGauge::new(rows, n)
        .map_err(|_| info_error("invalid equality tangent"))?;
    let mut basis: Vec<Vec<f64>> = Vec::new();
    let mut vector = vec![0.0; n];
    let tolerance = 64.0 * f64::EPSILON * n.max(1) as f64;
    for column in 0..n {
        if held[column] {
            continue;
        }
        vector.fill(0.0);
        vector[column] = 1.0;
        for _ in 0..2 {
            gauge.project(&mut vector);
            for other in &basis {
                let projection = crate::solve::dot(&vector, other);
                for (v, o) in vector.iter_mut().zip(other) {
                    *v -= projection * o;
                }
            }
        }
        let norm = libm::sqrt(crate::solve::dot(&vector, &vector));
        if norm > tolerance {
            basis.push(vector.iter().map(|x| x / norm).collect());
        }
    }
    Ok(basis)
}

fn rank_for(design: &DataDesign, basis: &[Vec<f64>], pair: [usize; 2]) -> Result<ContrastRank> {
    let pair = pair.map(|slot| {
        basis.iter().position(|column| {
            column[slot] == 1.0
                && column
                    .iter()
                    .enumerate()
                    .all(|(j, &v)| j == slot || v == 0.0)
        })
    });
    let [Some(a), Some(b)] = pair else {
        return Err(info_error(
            "firmware direction is not in the equality tangent",
        ));
    };
    design
        .tangent(basis)
        .map_err(info_error)?
        .contrast_rank([a, b])
        .map_err(info_error)
}

fn estimator_covariance(
    mut bread: Vec<f64>,
    prior: &[f64],
    held: &[bool],
    constraints: Vec<Vec<(usize, f64)>>,
    scores: &BTreeMap<crate::HoldoutGroupId, Vec<f64>>,
    coordinate_slots: &[(FirmwareCovarianceCoordinate, usize)],
    correction: bool,
) -> Option<ConditionalFirmwareCovariance> {
    if scores.len() < 2 || coordinate_slots.is_empty() {
        return None;
    }
    let n = held.len();
    let r = coordinate_slots.len();
    for (b, p) in bread.iter_mut().zip(prior) {
        *b += p;
    }
    let inverse = crate::uncertainty::projected_inverse(bread, held, constraints).ok()?;
    if coordinate_slots
        .iter()
        .any(|(_, slot)| held[*slot] || inverse.unknown_coordinate(*slot))
    {
        return None;
    }
    let (factor, band_factor) =
        crate::uncertainty::response_cluster_factors(scores.len(), correction);
    let mut sampling = vec![0.0; r * r];
    let mut prior_covariance = vec![0.0; r * r];
    let mut projected = vec![0.0; r];
    for score in scores.values() {
        for (p, (_, slot)) in projected.iter_mut().zip(coordinate_slots) {
            *p = crate::solve::dot(&inverse[slot * n..(slot + 1) * n], score);
        }
        for i in 0..r {
            for j in 0..=i {
                sampling[i * r + j] += factor * projected[i] * projected[j];
            }
        }
    }
    let mut applied = vec![0.0; n];
    for (i, (_, slot)) in coordinate_slots.iter().enumerate() {
        let z = &inverse[slot * n..(slot + 1) * n];
        for (p, value) in prior.chunks_exact(n).zip(&mut applied) {
            *value = crate::solve::dot(p, z);
        }
        for (j, (_, other)) in coordinate_slots[..=i].iter().enumerate() {
            prior_covariance[i * r + j] =
                crate::solve::dot(&inverse[other * n..(other + 1) * n], &applied);
            prior_covariance[j * r + i] = prior_covariance[i * r + j];
            sampling[j * r + i] = sampling[i * r + j];
        }
    }
    if sampling
        .iter()
        .chain(&prior_covariance)
        .any(|v| !v.is_finite())
    {
        return None;
    }
    Some(ConditionalFirmwareCovariance {
        coordinates: coordinate_slots.iter().map(|(c, _)| c.clone()).collect(),
        clusters: scores.len(),
        sampling,
        prior: prior_covariance,
        band_factor,
    })
}

/// One realization's arms after [`assess_arms`]: its data pass and the equality tangent the
/// conditional path's estimator covariance reuses.
struct ArmInformation<'a> {
    objective: BodyObjective,
    states: Vec<RealizationState>,
    body_state: BodyState,
    data: DataPass<'a>,
    constraints: Vec<Vec<(usize, f64)>>,
    held: Vec<bool>,
    n: usize,
}

/// Matched support, data-only contrast rank and boundary-dependent rank of each non-reference
/// arm of `body`'s one realization, recorded in `report` (docs/02 §4.2). They are evaluated at
/// the certified endpoint with the family Look, the body and every other realization held at
/// their endpoint values; the conditional and family paths share this one rule. `None` when no
/// comparison ran; the report's statuses then say why.
#[allow(clippy::too_many_arguments)]
fn assess_arms<'a>(
    body: &'a BodyData,
    state_indices: &[usize],
    realization_states: &[RealizationState],
    body_state: &BodyState,
    gauge: &ComponentGauge,
    designated: bool,
    looks: &BTreeMap<LookId, Look>,
    fixed_firmware: &BTreeMap<FamilyFirmwareId, [f64; 2]>,
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    local: &'a LocalFirmwareState,
    training: &TrainingSupport,
    report: &mut LocalFirmwareReport,
    remaining: &mut f64,
) -> Result<Option<ArmInformation<'a>>> {
    let realization = &body.realizations[0];
    let Some(reference) = &local.reference else {
        return Ok(None);
    };
    if !local.offsets.contains_key(reference) {
        return Ok(None);
    }
    let mut states = realization_states.to_vec();
    let mut body_state = body_state.clone();
    let objective = build_body_objective(
        body,
        state_indices,
        &mut states,
        &mut body_state,
        gauge,
        designated,
        false,
        options,
        false,
        true,
        &options.pinned_lambdas,
    )?;
    let Some(block) = objective.blocks.first() else {
        return Ok(None);
    };
    let mut retained = BTreeMap::<&FirmwareId, usize>::new();
    for sample in &block.problem.samples {
        if sample.weight > 0.0 {
            let tag = &realization.images[block.active[sample.image as usize]];
            *retained.entry(&tag.firmware).or_default() += 1;
        }
    }
    for row in &mut report.entries {
        row.retained_native_rows = retained.get(&row.firmware).copied().unwrap_or(0);
        if &row.firmware == reference {
            row.status = FirmwareEstimateStatus::StructuralReference;
            row.offset = Some([0.0; 2]);
        } else if local.offsets.contains_key(&row.firmware) {
            if row.retained_native_rows == 0 {
                row.status = FirmwareEstimateStatus::NoRowWeight;
            } else {
                // Every arm with weighted rows is a joint coordinate; the rules below record
                // what its training data resolved.
                row.status = FirmwareEstimateStatus::DataInformationUnavailable;
                row.offset = local.offsets.get(&row.firmware).copied();
            }
        }
    }
    if !retained.contains_key(reference) {
        // A held reference with no weighted row here: the arms are estimated against its
        // structural zero with no matched support (docs/02 §4.2).
        for row in &mut report.entries {
            if &row.firmware != reference && row.offset.is_some() {
                row.status = FirmwareEstimateStatus::MatchedSupportBelowRule;
            }
        }
        return Ok(None);
    }
    if block.layout.firmware.is_empty() {
        return Ok(None);
    }
    if *remaining < objective.sample_cost {
        for row in &mut report.entries {
            if &row.firmware != reference && row.offset.is_some() {
                row.status = FirmwareEstimateStatus::DataInformationBudgetUnavailable;
            }
        }
        return Ok(None);
    }
    *remaining -= objective.sample_cost;
    let layout = &block.layout;
    let state = &states[block.state_index];
    let mut noise = vec![None; contributors.len()];
    let mut n = layout.total;
    for (&image, entry) in block.active.iter().zip(&block.problem.images) {
        let contributor = realization.images[image].image.contributor;
        let ci = contributors
            .binary_search(&contributor)
            .map_err(|_| info_error("contributor absent"))?;
        if entry.has_likelihood_mass()
            && !options.pinned_sigma.contains_key(&contributor)
            && noise[ci].is_none()
        {
            noise[ci] = Some(n);
            n += 1;
        }
    }
    let mut units = vec![1.0; n];
    units[layout.clip] = options.fit.clip_prior.1;
    for slots in &layout.image {
        units[slots[0]] = options.fit.exposure_prior_sd;
        units[slots[1]] = options.fit.capture_wb_prior_sd.0;
        units[slots[2]] = options.fit.capture_wb_prior_sd.0;
    }
    for &slot in &layout.response {
        units[slot] = 1.0 / libm::sqrt(RESPONSE_PRIOR_PRECISION);
    }
    for (_, slots) in &layout.firmware {
        for i in 0..2 {
            units[slots[i]] = options.firmware_prior_sd[i];
        }
    }
    let mut shared_slots = vec![layout.clip];
    shared_slots.extend(layout.response.iter().copied());
    for (_, pair) in &layout.firmware {
        shared_slots.extend(pair);
    }
    let mut image_slots = BTreeMap::new();
    for (&image, slots) in block.active.iter().zip(&layout.image) {
        let mut columns = shared_slots.clone();
        columns.extend(slots);
        let ci = contributors
            .binary_search(&realization.images[image].image.contributor)
            .map_err(|_| info_error("contributor absent"))?;
        columns.extend(noise[ci]);
        columns.sort_unstable();
        image_slots.insert(image, columns);
    }
    let matches = layout
        .firmware
        .iter()
        .map(|(key, _)| {
            (
                key.clone(),
                MatchedDesign::new(training.matched_training(reference, key)),
            )
        })
        .collect();
    let mut data = DataPass {
        realization,
        reference,
        nu: options.fit.nu,
        units,
        noise,
        image_slots,
        matches,
        active_firmware: BTreeSet::new(),
        bread: vec![0.0; n * n],
        scores: BTreeMap::new(),
        groups_complete: true,
        scratch: Vec::new(),
    };
    let pass = body_pass(
        body,
        realization,
        &block.active,
        &block.problem.samples,
        &block.problem.layout,
        &block.spaces,
        &block.problem.terms,
        looks,
        fixed_firmware,
        layout,
        &body_state,
        state,
        sigma,
        contributors,
        options,
        &[[0.0; 6]; 6],
        true,
        None,
        &block.response_penalty,
        None,
        Some(&mut data),
    )?;
    if pass.infeasible || !data.active_firmware.contains(reference) {
        return Err(info_error(
            "certified native rows changed during data information assessment",
        ));
    }
    let mut constraints = BTreeMap::<usize, Vec<(usize, f64)>>::new();
    for row in &layout.exposure_weights {
        constraints
            .entry(row.mode)
            .or_default()
            .push((row.slot, row.weight));
    }
    let constraints: Vec<_> = constraints.into_values().collect();
    let mut held = vec![false; n];
    held[layout.clip] = state.clip <= CLIP_K_MIN || state.clip >= CLIP_K_MAX;
    for ((&slot, lower), &value) in layout
        .response
        .iter()
        .zip(response_lower(block, body, looks))
        .zip(&state.coefficients)
    {
        held[slot] = value <= lower;
    }
    for (ci, slot) in data.noise.iter().enumerate() {
        if let Some(slot) = slot {
            held[*slot] = sigma[ci] <= -6.0 + 1e-12 || sigma[ci] >= 6.0 - 1e-12;
        }
    }
    let full = tangent_basis(n, &constraints, &data.units, &vec![false; n])?;
    let bounded = held
        .iter()
        .any(|&v| v)
        .then(|| tangent_basis(n, &constraints, &data.units, &held))
        .transpose()?;
    for row in &mut report.entries {
        if &row.firmware == reference {
            row.status = FirmwareEstimateStatus::StructuralReference;
            row.offset = Some([0.0; 2]);
            continue;
        }
        let Some(matched) = data.matches.get_mut(&row.firmware) else {
            continue;
        };
        row.matched_training_units = matched.retain_informative();
        if row.matched_training_units.iter().any(|&count| count < 2) {
            row.status = FirmwareEstimateStatus::MatchedSupportBelowRule;
            continue;
        }
        let pair = layout
            .firmware
            .iter()
            .find(|(key, _)| key == &row.firmware)
            .expect("matched contrast slots")
            .1;
        let rank = matched.reduce(n).and_then(|design| {
            let rank = rank_for(&design, &full, pair)?;
            if let Some(bounded) = &bounded {
                row.boundary_dependent_rank = rank_for(&design, bounded, pair)?.rank > rank.rank;
            }
            Ok(rank)
        });
        let rank = match rank {
            Ok(rank) => rank,
            Err(error) => {
                tracing::warn!(%error, "firmware arm rank unavailable");
                row.status = FirmwareEstimateStatus::DataInformationUnavailable;
                continue;
            }
        };
        row.status = if rank.rank == 2 {
            FirmwareEstimateStatus::ConditionalPredictiveOffset
        } else {
            FirmwareEstimateStatus::DataRankDeficient
        };
        row.rank = Some(rank);
    }
    Ok(Some(ArmInformation {
        objective,
        states,
        body_state,
        data,
        constraints,
        held,
        n,
    }))
}

/// The certified native endpoint of a family fit, at which its member realizations' arms are
/// assessed.
pub(super) struct FamilyEndpoint<'a> {
    pub(super) certified: bool,
    pub(super) state_indices: &'a [Vec<usize>],
    pub(super) body_states: &'a [BodyState],
    pub(super) realization_states: &'a [RealizationState],
    pub(super) looks: &'a BTreeMap<LookId, Look>,
    pub(super) groups: &'a [Vec<usize>],
    pub(super) gauges: &'a [ComponentGauge],
    pub(super) designated: &'a [bool],
    pub(super) sigma: &'a [f64],
    pub(super) contributors: &'a [ContributorId],
}

/// One family member realization's firmware entries under the shared rule of [`assess_arms`].
/// The realization's family arms take their endpoint offsets, so the assessment sees the fitted
/// state; units come from the support inventory, as on the conditional path.
#[allow(clippy::too_many_arguments)]
pub(super) fn assess_member_arms(
    endpoint: &FamilyEndpoint<'_>,
    body: &BodyData,
    body_index: usize,
    realization_index: usize,
    reference: &FirmwareId,
    firmware: &BTreeMap<FamilyFirmwareId, [f64; 2]>,
    options: &HierOptions,
    remaining: &mut f64,
) -> Result<Vec<LocalFirmwareEntry>> {
    let realization = &body.realizations[realization_index];
    let body_state = &endpoint.body_states[body_index];
    let mut offsets: BTreeMap<FirmwareId, [f64; 2]> = realization
        .images
        .iter()
        .filter(|tag| tag.image.intent == ImageIntent::Native)
        .map(|tag| {
            let key = realization.firmware_key(&tag.firmware);
            (
                tag.firmware.clone(),
                firmware.get(&key).copied().unwrap_or([0.0; 2]),
            )
        })
        .collect();
    offsets.insert(reference.clone(), [0.0; 2]);
    let local = LocalFirmwareState {
        reference: Some(reference.clone()),
        offsets,
    };
    let training = training_support(realization, body_state, options)?;
    let mut report = initial_report(realization, &training, &local);
    if endpoint.certified {
        let member = BodyData {
            realizations: vec![realization.clone()],
            ..body.clone()
        };
        let mut state = endpoint.realization_states
            [endpoint.state_indices[body_index][realization_index]]
            .clone();
        state.local_firmware = Some(local.clone());
        let component = endpoint
            .groups
            .iter()
            .position(|group| group.contains(&body_index))
            .ok_or_else(|| info_error("family member body outside every component"))?;
        assess_arms(
            &member,
            &[0],
            &[state],
            body_state,
            &endpoint.gauges[component],
            endpoint.designated[body_index],
            endpoint.looks,
            firmware,
            endpoint.sigma,
            endpoint.contributors,
            options,
            &local,
            &training,
            &mut report,
            remaining,
        )?;
    }
    Ok(report.entries)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn assess_local_firmware(
    input: &HierInput,
    state_indices: &[Vec<usize>],
    body_states: &[BodyState],
    realization_states: &[RealizationState],
    looks: &BTreeMap<LookId, Look>,
    fixed_firmware: &BTreeMap<FamilyFirmwareId, [f64; 2]>,
    _groups: &[Vec<usize>],
    gauges: &[ComponentGauge],
    designated: &[bool],
    sigma: &[f64],
    contributors: &[ContributorId],
    options: &HierOptions,
    native_certified: bool,
    remaining: &mut f64,
) -> Result<Vec<LocalFirmwareReport>> {
    if options.local_firmware.is_empty() {
        return Ok(Vec::new());
    }
    let body = &input.bodies[0];
    let realization = &body.realizations[0];
    let local = realization_states[state_indices[0][0]]
        .local_firmware
        .as_ref()
        .expect("local firmware owner initialized");
    let training = training_support(realization, &body_states[0], options)?;
    let mut report = initial_report(realization, &training, local);
    if !native_certified {
        return Ok(vec![report]);
    }
    let Some(ArmInformation {
        objective,
        states,
        body_state,
        data,
        constraints,
        held,
        n,
    }) = assess_arms(
        body,
        &state_indices[0],
        realization_states,
        &body_states[0],
        &gauges[0],
        designated[0],
        looks,
        fixed_firmware,
        sigma,
        contributors,
        options,
        local,
        &training,
        &mut report,
        remaining,
    )?
    else {
        return Ok(vec![report]);
    };
    let reference = local
        .reference
        .as_ref()
        .expect("assessed arms have a reference");
    let block = objective
        .blocks
        .first()
        .expect("assessed arms have a block");
    let layout = &block.layout;
    let state = &states[block.state_index];
    let mut reserve = Vec::new();
    for row in &report.entries {
        if row.status == FirmwareEstimateStatus::ConditionalPredictiveOffset
            && heldout::reserve_eligible(
                realization,
                &body_state,
                options,
                reference,
                &row.firmware,
                &data.matches[&row.firmware].support,
            )?
        {
            reserve.push(row.firmware.clone());
        }
    }
    let baseline = if reserve.is_empty() || *remaining <= 0.0 {
        None
    } else {
        heldout::prepare_baseline(input, options, &local.offsets, remaining)?
    };
    for row in &mut report.entries {
        if row.offset.is_some() && &row.firmware != reference {
            let matched = &data.matches[&row.firmware];
            let mut diagnostic = heldout::assess_heldout(
                realization,
                &body_state,
                state,
                &looks[&realization.target.family],
                reference,
                &row.firmware,
                options,
                &matched.support,
                baseline.as_ref(),
            )?;
            diagnostic.train_counts = row.matched_training_units;
            row.heldout = Some(diagnostic);
        }
    }
    if data.groups_complete
        && report
            .entries
            .iter()
            .any(|row| row.status == FirmwareEstimateStatus::ConditionalPredictiveOffset)
    {
        let mut prior = vec![0.0; n * n];
        let (_, local_floors) = body_floors(&objective, &[[0.0; 6]; 6], options, None);
        for (slot, precision) in local_floors[0].iter().copied().enumerate() {
            prior[slot * n + slot] = precision;
        }
        for &(i, j, value) in &block.response_penalty {
            prior[layout.response[i] * n + layout.response[j]] += value;
        }
        for (ci, slot) in data.noise.iter().enumerate() {
            if let Some(slot) = slot {
                prior[slot * n + slot] =
                    4.0 * options.fit.sigma_prior.1 * libm::exp(-2.0 * sigma[ci]);
            }
        }
        let mut coordinates = vec![(FirmwareCovarianceCoordinate::Clip, layout.clip)];
        coordinates.extend(
            block
                .problem
                .parameter_ids
                .iter()
                .cloned()
                .zip(layout.response.iter().copied())
                .map(|(id, slot)| (FirmwareCovarianceCoordinate::Response(id), slot)),
        );
        for (key, pair) in &layout.firmware {
            coordinates.push((FirmwareCovarianceCoordinate::Tone(key.clone()), pair[0]));
            coordinates.push((FirmwareCovarianceCoordinate::LogGain(key.clone()), pair[1]));
        }
        for (&id, &slot) in contributors.iter().zip(&data.noise) {
            if let Some(slot) = slot {
                coordinates.push((FirmwareCovarianceCoordinate::LogNoise(id), slot));
            }
        }
        // An active nuisance bound is explicit in the report; conditional covariance
        // at that boundary is unavailable rather than treating fixed coordinates as evidence.
        report.covariance = estimator_covariance(
            data.bread,
            &prior,
            &held,
            constraints,
            &data.scores,
            &coordinates,
            options.fit.sandwich_correction,
        );
    }
    Ok(vec![report])
}
