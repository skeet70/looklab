// SPDX-License-Identifier: AGPL-3.0-or-later
//! Common support of version-independent native input, never rendered output.
use super::super::*;
use crate::HoldoutGroupId;
use crate::model_error::{MODEL_C_BINS, MODEL_S_BINS, cell};
use crate::types::CaptureKey;
use looklab_color::Xyz;
use looklab_model::LookInput;
use looklab_model::realization::{ControlValue, Settings};
use looklab_samples::OutputSpace;
use looklab_schema::ControlKey;

// Same near-neutral classification as the native problem. Hue is undefined here.
const NEUTRAL_C: f64 = 12.0;
pub(super) type Unit = HoldoutGroupId;
pub(super) type SettingsKey = BTreeMap<ControlKey, ControlValue>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Stratum {
    pub(super) settings: SettingsKey,
    pub(super) mode: ExposureModeId,
    pub(super) wb: WbModeClass,
    pub(super) encoding: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Cell {
    pub(super) bin: usize,
    pub(super) stratum: Stratum,
}

// s, hue, chroma, relative starting EV, absolute capture EV and two RAW WB ratios.
pub(super) type Point = [f64; 7];
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct InputRange {
    pub(super) low: Point,
    pub(super) high: Point,
}
impl InputRange {
    fn point(point: Point) -> Self {
        Self {
            low: point,
            high: point,
        }
    }
    fn union(&mut self, other: Self) {
        for i in 0..self.low.len() {
            self.low[i] = self.low[i].min(other.low[i]);
            self.high[i] = self.high[i].max(other.high[i]);
        }
    }
    fn intersect(self, other: Self) -> Option<Self> {
        let low = core::array::from_fn(|i| self.low[i].max(other.low[i]));
        let high = core::array::from_fn(|i| self.high[i].min(other.high[i]));
        (0..low.len())
            .all(|i| low[i] <= high[i])
            .then_some(Self { low, high })
    }
    fn contains(self, point: Point) -> bool {
        (0..point.len()).all(|i| self.low[i] <= point[i] && point[i] <= self.high[i])
    }
}

#[derive(Clone, Default)]
struct Identity {
    units: BTreeSet<Unit>,
    captures: BTreeSet<CaptureKey>,
    raw_groups: BTreeSet<[u8; 16]>,
}
impl Identity {
    fn add(&mut self, tag: &HierImage) {
        self.units.extend(tag.image.holdout_group);
        self.captures.extend(tag.image.capture_key());
        self.raw_groups
            .extend(tag.image.capture_group().map(|g| *g.as_bytes()));
    }
    fn overlaps(&self, tag: &HierImage) -> bool {
        tag.image
            .holdout_group
            .is_some_and(|id| self.units.contains(&id))
            || tag
                .image
                .capture_key()
                .is_some_and(|key| self.captures.contains(&key))
            || tag
                .image
                .capture_group()
                .is_some_and(|g| self.raw_groups.contains(g.as_bytes()))
    }
}

fn defaults(realization: &RealizationData) -> Result<SettingsKey> {
    let mut out = BTreeMap::new();
    if let Some(model) = &realization.model {
        if model.body != realization.id.body
            || model.epoch != realization.id.epoch.get()
            || model.base_sim != realization.id.native_sim
        {
            return Err(FitError::Hierarchy(
                "firmware support settings belong to a different realization".into(),
            ));
        }
        let mut insert = |key: &ControlKey, value: ControlValue| -> Result<()> {
            if out.get(key).is_some_and(|previous| previous != &value) {
                return Err(FitError::Hierarchy(
                    "ambiguous firmware support setting defaults".into(),
                ));
            }
            out.insert(key.clone(), value);
            Ok(())
        };
        for control in &model.support.controls {
            insert(&control.key, control.default.clone())?;
        }
        for control in &model.controls {
            insert(&control.key, control.default.clone())?;
        }
        for control in &model.wb.controls {
            insert(&control.key, control.default.clone())?;
        }
        for step in &model.exposure.steps {
            insert(&step.key, ControlValue::Step(step.default))?;
        }
    }
    Ok(out)
}
fn effective_settings(defaults: &SettingsKey, settings: &Settings) -> SettingsKey {
    let mut out = defaults.clone();
    out.extend(
        settings
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    out
}
fn source_modes(tag: &HierImage) -> Option<(ExposureModeId, WbModeClass, u8)> {
    if tag.wb_mode.0 == u32::MAX || tag.image.exposure_mode.0 == u32::MAX {
        return None;
    }
    if tag
        .image
        .setting_source
        .keys()
        .any(|key| tag.image.settings.get(key).is_none())
    {
        return None;
    }
    let encoding = match tag.image.samples.header().output_space {
        OutputSpace::Srgb => 0,
        OutputSpace::AdobeRgb => 1,
    };
    Some((tag.image.exposure_mode, tag.wb_mode, encoding))
}
fn stratum(defaults: &SettingsKey, tag: &HierImage) -> Option<Stratum> {
    let (mode, wb, encoding) = source_modes(tag)?;
    Some(Stratum {
        settings: effective_settings(defaults, &tag.image.settings),
        mode,
        wb,
        encoding,
    })
}
fn same_settings(expected: &SettingsKey, defaults: &SettingsKey, actual: &Settings) -> bool {
    expected.len()
        == defaults.len()
            + actual
                .iter()
                .filter(|(key, _)| !defaults.contains_key(*key))
                .count()
        && expected
            .iter()
            .all(|(key, value)| actual.get(key).or_else(|| defaults.get(key)) == Some(value))
}
fn coordinates(body: &BodyState, tag: &HierImage, rgb: [f64; 3]) -> Option<(usize, Point)> {
    let image = &tag.image;
    let hint = image.exposure_hint;
    let (_, xi) = body
        .xi
        .iter()
        .find(|(mode, _)| *mode == image.exposure_mode)?;
    let (_, omega) = body.omega.iter().find(|(class, _)| *class == tag.wb_mode)?;
    let ev = *xi + hint.clamp(-8.0, 8.0);
    let scale = libm::pow(2.0, ev);
    let raw = [
        rgb[0] * libm::exp(omega[0]) * scale,
        rgb[1] * scale,
        rgb[2] * libm::exp(omega[1]) * scale,
    ];
    let xyz = image.transform.mul(&body.delta.transform()).mul_vec(raw);
    if !hint.is_finite() || !xyz.iter().all(|v| v.is_finite()) || xyz[1] <= 0.0 {
        return None;
    }
    let input = LookInput::new(Xyz::from_array(xyz));
    let margin = looklab_model::look::domain_margin(&input);
    if input.xyz.to_array() != xyz || !margin.is_finite() || margin <= 0.0 {
        return None;
    }
    let (bin, hue) = input_bin(&input);
    let header = image.samples.header();
    let wb = header.wb_multipliers.map(f64::from);
    let point = [
        input.s,
        hue,
        input.c_in,
        ev,
        f64::from(header.exposure_hint_ev),
        wb[0] / wb[1],
        wb[2] / wb[1],
    ];
    point.iter().all(|v| v.is_finite()).then_some((bin, point))
}

fn input_bin(input: &LookInput) -> (usize, f64) {
    let bin = cell(input);
    if input.c_in < NEUTRAL_C {
        let bins_per_hue = MODEL_S_BINS * MODEL_C_BINS;
        (
            crate::model_error::MODEL_HUE_BINS * bins_per_hue + bin % bins_per_hue,
            0.0,
        )
    } else {
        let hue = input.h_in % 360.0;
        (bin, if hue < 0.0 { hue + 360.0 } else { hue })
    }
}

type UnitRanges = BTreeMap<Unit, InputRange>;
type FirmwareCells = BTreeMap<Cell, UnitRanges>;

pub(super) struct TrainingSupport {
    body: BodyState,
    defaults: SettingsKey,
    by_firmware: BTreeMap<FirmwareId, FirmwareCells>,
    native_captures: BTreeMap<FirmwareId, BTreeSet<CaptureKey>>,
    /// Units that hold this version's eligible photos and another version's too; they vote in
    /// neither arm.
    shared: BTreeMap<FirmwareId, BTreeSet<Unit>>,
    images: Vec<HierImage>,
    fit: FitOptions,
}

#[derive(Clone, Debug)]
pub(super) struct MatchedCell {
    pub(super) range: InputRange,
    pub(super) units: [BTreeSet<Unit>; 2],
}

pub(super) struct MatchedSupport {
    body: BodyState,
    defaults: SettingsKey,
    firmware: [FirmwareId; 2],
    pub(super) cells: BTreeMap<Cell, MatchedCell>,
}
impl MatchedSupport {
    pub(super) fn counts(&self) -> [usize; 2] {
        core::array::from_fn(|arm| {
            self.cells
                .values()
                .flat_map(|cell| cell.units[arm].iter())
                .collect::<BTreeSet<_>>()
                .len()
        })
    }
    pub(super) fn eligible(&self) -> bool {
        self.counts().iter().all(|count| *count >= 2)
    }
    /// The endpoint must separately count units with nonzero actual data information.
    /// `rgb` is the original (WB-linear) camera input, not an endpoint scene value.
    pub(super) fn cell_for(&self, tag: &HierImage, rgb: [f64; 3]) -> Option<&Cell> {
        if tag.image.intent != ImageIntent::Native {
            return None;
        }
        let arm = self.firmware.iter().position(|fw| fw == &tag.firmware)?;
        let unit = tag.image.holdout_group?;
        let modes = source_modes(tag)?;
        let (bin, point) = coordinates(&self.body, tag, rgb)?;
        let first = Cell {
            bin,
            stratum: Stratum {
                settings: BTreeMap::new(),
                mode: ExposureModeId(0),
                wb: WbModeClass(0),
                encoding: 0,
            },
        };
        self.cells
            .range(first..)
            .take_while(|(key, _)| key.bin == bin)
            .find(|(key, cell)| {
                let stratum = &key.stratum;
                (stratum.mode, stratum.wb, stratum.encoding) == modes
                    && cell.units[arm].contains(&unit)
                    && cell.range.contains(point)
                    && same_settings(&stratum.settings, &self.defaults, &tag.image.settings)
            })
            .map(|(key, _)| key)
    }
}
impl TrainingSupport {
    pub(super) fn counts(&self) -> BTreeMap<FirmwareId, usize> {
        self.by_firmware
            .iter()
            .map(|(fw, cells)| {
                (
                    fw.clone(),
                    cells
                        .values()
                        .flat_map(|units| units.keys())
                        .collect::<BTreeSet<_>>()
                        .len(),
                )
            })
            .collect()
    }
    pub(super) fn capture_counts(&self) -> BTreeMap<FirmwareId, usize> {
        self.native_captures
            .iter()
            .map(|(firmware, keys)| (firmware.clone(), keys.len()))
            .collect()
    }
    pub(super) fn shared_counts(&self) -> BTreeMap<FirmwareId, usize> {
        self.shared
            .iter()
            .map(|(firmware, units)| (firmware.clone(), units.len()))
            .collect()
    }
    pub(super) fn matched_training(
        &self,
        reference: &FirmwareId,
        other: &FirmwareId,
    ) -> MatchedSupport {
        self.matched(reference, other, None)
    }
    pub(super) fn matched_reserve(
        &self,
        reference: &FirmwareId,
        other: &FirmwareId,
        training: &MatchedSupport,
    ) -> MatchedSupport {
        self.matched(reference, other, Some(training))
    }
    fn matched(
        &self,
        reference: &FirmwareId,
        other: &FirmwareId,
        training: Option<&MatchedSupport>,
    ) -> MatchedSupport {
        let mut matched = MatchedSupport {
            body: self.body.clone(),
            defaults: self.defaults.clone(),
            firmware: [reference.clone(), other.clone()],
            cells: BTreeMap::new(),
        };
        if reference == other {
            return matched;
        }
        let (Some(left), Some(right)) =
            (self.by_firmware.get(reference), self.by_firmware.get(other))
        else {
            return matched;
        };
        for (cell, left_units) in left {
            let Some(right_units) = right.get(cell) else {
                continue;
            };
            let exclusive = |units: &UnitRanges, opposite: &UnitRanges| {
                units
                    .iter()
                    .filter(|(unit, _)| !opposite.contains_key(unit))
                    .map(|(_, range)| *range)
                    .reduce(|mut a, b| {
                        a.union(b);
                        a
                    })
            };
            let (Some(l), Some(r)) = (
                exclusive(left_units, right_units),
                exclusive(right_units, left_units),
            ) else {
                continue;
            };
            let Some(range) = l.intersect(r) else {
                continue;
            };
            let range = if let Some(training) = training {
                let Some(range) = training
                    .cells
                    .get(cell)
                    .and_then(|cell| cell.range.intersect(range))
                else {
                    continue;
                };
                range
            } else {
                range
            };
            let contributing = |units: &UnitRanges, opposite: &UnitRanges| {
                units
                    .iter()
                    .filter(|(unit, bounds)| {
                        !opposite.contains_key(unit) && bounds.intersect(range).is_some()
                    })
                    .map(|(unit, _)| *unit)
                    .collect::<BTreeSet<_>>()
            };
            let units = [
                contributing(left_units, right_units),
                contributing(right_units, left_units),
            ];
            if units.iter().all(|units| !units.is_empty()) {
                matched
                    .cells
                    .insert(cell.clone(), MatchedCell { range, units });
            }
        }
        if matched.cells.is_empty() {
            return matched;
        }
        // Range bounds alone can intersect between two samples. Require an
        // actual retained positive row in the intersection from each counted unit.
        let mut seen = BTreeMap::<Cell, [BTreeSet<Unit>; 2]>::new();
        for tag in &self.images {
            let Some(arm) = matched.firmware.iter().position(|fw| fw == &tag.firmware) else {
                continue;
            };
            let Some(unit) = tag.image.holdout_group else {
                continue;
            };
            let Some(stratum) = stratum(&self.defaults, tag) else {
                continue;
            };
            let candidates: BTreeMap<usize, (&Cell, InputRange)> = matched
                .cells
                .iter()
                .filter(|(cell, matched)| {
                    cell.stratum == stratum && matched.units[arm].contains(&unit)
                })
                .map(|(cell, matched)| (cell.bin, (cell, matched.range)))
                .collect();
            if candidates.is_empty() {
                continue;
            }
            visit_points(&self.body, tag, &self.fit, |bin, point| {
                if let Some((cell, range)) = candidates.get(&bin)
                    && range.contains(point)
                {
                    seen.entry((**cell).clone()).or_default()[arm].insert(unit);
                }
            });
        }
        matched.cells.retain(|key, cell| {
            let Some(units) = seen.remove(key) else {
                return false;
            };
            if units.iter().any(BTreeSet::is_empty) {
                return false;
            }
            cell.units = units;
            true
        });
        matched
    }
}

fn visit_points(
    body: &BodyState,
    tag: &HierImage,
    fit: &FitOptions,
    mut visitor: impl FnMut(usize, Point),
) {
    let image = &tag.image;
    let (trust, sample_trust) = image.stage_weights.body(FitStage::Native).map_or(
        (image.trust_weight, image.sample_trust.as_deref()),
        |weights| (weights.trust_weight, weights.sample_trust.as_deref()),
    );
    if !trust.is_finite() || trust <= 0.0 || fit.n_eff <= 0.0 || fit.max_samples_per_image == 0 {
        return;
    }
    let hint = image.exposure_hint.clamp(-8.0, 8.0);
    let scale = libm::pow(2.0, hint + image.nominal_mode_offset.ev());
    let density = image.samples.density_w();
    let rgb = image.samples.in_rgb();
    for index in crate::problem::sample_order(image, fit) {
        let index = index as usize;
        if density[index] <= 0.0
            || sample_trust.is_some_and(|w| !w[index].is_finite() || w[index] <= 0.0)
        {
            continue;
        }
        let rgb = rgb[index].map(f64::from);
        let prior = crate::problem::prior_input(image.transform, rgb, scale);
        if !crate::problem::eligible(
            &prior,
            image.transform,
            rgb,
            hint,
            image.nominal_mode_offset,
            fit,
        ) {
            continue;
        }
        if let Some((bin, point)) = coordinates(body, tag, rgb) {
            visitor(bin, point);
        }
    }
}

fn inventory<'a>(
    realization: &RealizationData,
    body: &BodyState,
    options: &HierOptions,
    images: impl Iterator<Item = &'a HierImage>,
    excluded: &Identity,
    reserved: Option<&BTreeSet<Unit>>,
) -> Result<TrainingSupport> {
    let mut result = TrainingSupport {
        body: body.clone(),
        defaults: defaults(realization)?,
        by_firmware: BTreeMap::new(),
        native_captures: BTreeMap::new(),
        shared: BTreeMap::new(),
        images: Vec::new(),
        fit: options.fit,
    };
    // A mixed-firmware conservative unit cannot vote in two arms; distinct valid
    // native captures in it still count toward the choice of structural reference.
    let images: Vec<_> = images
        .filter(|tag| tag.image.intent == ImageIntent::Native)
        .collect();
    let mut claims = BTreeMap::<Unit, BTreeSet<&FirmwareId>>::new();
    type Claims<'a> = (BTreeSet<Unit>, BTreeSet<&'a FirmwareId>);
    let mut captures = BTreeMap::<CaptureKey, Claims<'_>>::new();
    let mut groups = BTreeMap::<[u8; 16], Claims<'_>>::new();
    for tag in &images {
        let unit = tag.image.holdout_group;
        if let Some(unit) = unit {
            claims.entry(unit).or_default().insert(&tag.firmware);
        }
        if let Some(key) = tag.image.capture_key() {
            let claim = captures.entry(key).or_default();
            claim.0.extend(unit);
            claim.1.insert(&tag.firmware);
        }
        if let Some(group) = tag.image.capture_group() {
            let claim = groups.entry(*group.as_bytes()).or_default();
            claim.0.extend(unit);
            claim.1.insert(&tag.firmware);
        }
    }
    let mut ambiguous_identity = BTreeSet::new();
    ambiguous_identity.extend(
        captures
            .values()
            .chain(groups.values())
            .filter(|(units, firmwares)| units.len() > 1 || firmwares.len() > 1)
            .flat_map(|(units, _)| units.iter().copied()),
    );
    ambiguous_identity.extend(
        images
            .iter()
            .filter(|tag| excluded.overlaps(tag))
            .filter_map(|tag| tag.image.holdout_group),
    );
    let ambiguous_arm: BTreeSet<_> = claims
        .iter()
        .filter(|(_, fw)| fw.len() > 1)
        .map(|(unit, _)| *unit)
        .collect();
    for (image_index, tag) in images.into_iter().enumerate() {
        let image = &tag.image;
        let Some(unit) = image.holdout_group else {
            continue;
        };
        if ambiguous_identity.contains(&unit)
            || reserved.is_some_and(|units| !units.contains(&unit))
            || tag.firmware.body != realization.id.body
            || tag.firmware.epoch != realization.id.epoch
            || tag
                .firmware
                .version
                .as_str()
                .split('.')
                .all(|part| part.bytes().all(|c| c == b'0'))
        {
            continue;
        }
        let Some(stratum) = stratum(&result.defaults, tag) else {
            continue;
        };
        let sample_trust = image
            .stage_weights
            .body(FitStage::Native)
            .map_or(image.sample_trust.as_deref(), |weights| {
                weights.sample_trust.as_deref()
            });
        if let Some(weights) = sample_trust
            && weights.len() != image.samples.n()
        {
            return Err(FitError::SampleTrustLength {
                image: image_index,
                found: weights.len(),
                expected: image.samples.n(),
            });
        }
        let mut per_image = BTreeMap::<usize, InputRange>::new();
        visit_points(body, tag, &options.fit, |bin, point| {
            let range = InputRange::point(point);
            per_image
                .entry(bin)
                .and_modify(|r| r.union(range))
                .or_insert(range);
        });
        if per_image.is_empty() {
            continue;
        }
        if let Some(key) = image.capture_key() {
            result
                .native_captures
                .entry(tag.firmware.clone())
                .or_default()
                .insert(key);
        }
        if ambiguous_arm.contains(&unit) {
            result
                .shared
                .entry(tag.firmware.clone())
                .or_default()
                .insert(unit);
            continue;
        }
        result.images.push(tag.clone());
        let cells = result.by_firmware.entry(tag.firmware.clone()).or_default();
        for (bin, range) in per_image {
            cells
                .entry(Cell {
                    stratum: stratum.clone(),
                    bin,
                })
                .or_default()
                .entry(unit)
                .and_modify(|r| r.union(range))
                .or_insert(range);
        }
    }
    Ok(result)
}

pub(super) fn training_support(
    realization: &RealizationData,
    body_state: &BodyState,
    options: &HierOptions,
) -> Result<TrainingSupport> {
    let mut reserved = Identity::default();
    for entry in &options.reserved_holdouts {
        reserved.units.extend(entry.units.iter().copied());
        for tag in &entry.images {
            reserved.add(tag);
        }
    }
    inventory(
        realization,
        body_state,
        options,
        realization.images.iter(),
        &reserved,
        None,
    )
}

pub(super) fn heldout_support(
    realization: &RealizationData,
    body_state: &BodyState,
    options: &HierOptions,
) -> Result<TrainingSupport> {
    let mut training = Identity::default();
    for tag in &realization.images {
        training.add(tag);
    }
    let reserved: Vec<_> = options
        .reserved_holdouts
        .iter()
        .filter(|entry| entry.realization == realization.id)
        .collect();
    // ReservedRealization lacks an independent target id: ambiguous duplicate entries cannot be attributed to an exact target.
    if reserved.len() != 1 {
        return inventory(
            realization,
            body_state,
            options,
            core::iter::empty(),
            &training,
            None,
        );
    }
    inventory(
        realization,
        body_state,
        options,
        reserved[0].images.iter(),
        &training,
        Some(&reserved[0].units),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_samples::{
        InputSpace, PrepParamsHash, PrepVersion, PriorTransformVersion, SampleFlags, SampleHeader,
        SampleSet,
    };
    use looklab_schema::{SimKey, TargetVersion};

    fn body() -> BodyState {
        BodyState {
            delta: Delta6::ZERO,
            xi: vec![(ExposureModeId(0), 0.0)],
            omega: vec![(WbModeClass(0), [0.0; 2])],
        }
    }

    fn realization() -> RealizationData {
        RealizationData {
            id: BodyRealizationId {
                body: BodyId::new("test/body").unwrap(),
                epoch: ControlEpochId::new(1),
                native_sim: SimKey::new("native").unwrap(),
            },
            target: FamilyTargetId {
                family: LookId::new("test-look").unwrap(),
                version: TargetVersion::new(1).unwrap(),
            },
            images: Vec::new(),
            model: None,
            warm: None,
        }
    }

    fn image(
        id: &BodyRealizationId,
        version: &str,
        unit: u8,
        absolute_ev: f32,
        ys: &[f32],
    ) -> HierImage {
        let n = ys.len();
        let w = looklab_model::solve::reference_white();
        let raw = ys
            .iter()
            .map(|y| [(w.x as f32) * y, *y, (w.z as f32) * y])
            .collect();
        let samples = SampleSet::new(
            SampleHeader {
                n: n as u32,
                input_space: InputSpace::CameraRgbWbLinear,
                output_space: OutputSpace::Srgb,
                wb_multipliers: [1.0; 3],
                cct_hint_k: 5500.0,
                exposure_hint_ev: absolute_ev,
                rerender_group: None,
                prep_version: PrepVersion::new(1),
                prior_transform_version: PriorTransformVersion::new(1),
                prep_params_hash: PrepParamsHash::new([0; 32]),
            },
            raw,
            vec![[0.4; 3]; n],
            vec![1.0; n],
            vec![SampleFlags::NONE; n],
        )
        .unwrap();
        let mut image = FitImage::new(samples, Mat3::IDENTITY);
        image.holdout_group = Some(Unit::new([unit; 32]));
        HierImage {
            image,
            firmware: FirmwareId::new(id.body.clone(), id.epoch, version).unwrap(),
            wb_mode: WbModeClass(0),
        }
    }

    fn raw_group(tag: &mut HierImage, group: u8) {
        let samples = &tag.image.samples;
        let mut header = samples.header().clone();
        header.rerender_group = Some(looklab_samples::RerenderGroupId::new([group; 16]));
        tag.image.samples = SampleSet::new(
            header,
            samples.in_rgb().to_vec(),
            samples.out_rgb().to_vec(),
            samples.density_w().to_vec(),
            samples.flags().to_vec(),
        )
        .unwrap()
        .into();
    }

    fn matched(realization: &RealizationData, options: &HierOptions) -> MatchedSupport {
        let reference =
            FirmwareId::new(realization.id.body.clone(), realization.id.epoch, "1").unwrap();
        let other =
            FirmwareId::new(realization.id.body.clone(), realization.id.epoch, "2").unwrap();
        training_support(realization, &body(), options)
            .unwrap()
            .matched_training(&reference, &other)
    }

    #[test]
    fn matched_native_ranges_require_distinct_units_and_known_modes() {
        let mut r = realization();
        for (version, unit) in [("1", 1), ("1", 2), ("2", 3), ("2", 4)] {
            r.images
                .push(image(&r.id, version, unit, 3.0, &[0.25, 0.35]));
        }
        r.images.push(r.images[0].clone());
        let mut recipe = image(&r.id, "2", 5, 3.0, &[0.25, 0.35]);
        recipe.image.intent = ImageIntent::Recipe;
        r.images.push(recipe);
        let mut unidentified = image(&r.id, "2", 6, 3.0, &[0.25, 0.35]);
        unidentified.image.holdout_group = None;
        r.images.push(unidentified);
        r.images.push(image(&r.id, "0.0", 7, 3.0, &[0.25, 0.35]));
        let mut unknown_mode = image(&r.id, "2", 8, 3.0, &[0.25, 0.35]);
        unknown_mode.wb_mode = WbModeClass(u32::MAX);
        r.images.push(unknown_mode);
        let mut weightless = image(&r.id, "2", 9, 3.0, &[0.25, 0.35]);
        weightless.image.stage_weights.native_body = Some(crate::types::ImageWeights {
            trust_weight: 0.0,
            sample_trust: None,
            duplicates: 1,
        });
        r.images.push(weightless);
        let mut unknown_setting = image(&r.id, "2", 10, 3.0, &[0.25, 0.35]);
        unknown_setting.image.setting_source.insert(
            ControlKey::new("unknown").unwrap(),
            looklab_schema::SettingSource::Declared,
        );
        r.images.push(unknown_setting);
        let opts = HierOptions::default();
        let support = training_support(&r, &body(), &opts).unwrap();
        assert_eq!(
            support.counts().values().copied().collect::<Vec<_>>(),
            vec![2, 2]
        );
        let overlap = matched(&r, &opts);
        assert_eq!(overlap.counts(), [2, 2]);
        assert!(overlap.eligible());
        assert!(
            overlap
                .cell_for(
                    &r.images[0],
                    r.images[0].image.samples.in_rgb()[0].map(f64::from)
                )
                .is_some()
        );
        r.images.push(image(&r.id, "2", 1, 3.0, &[0.09]));
        assert_eq!(matched(&r, &opts).counts(), [1, 2]);
        let _ = r.images.pop();
        r.images[2] = image(&r.id, "2", 3, 4.0, &[0.25, 0.35]);
        r.images[3] = image(&r.id, "2", 4, 4.0, &[0.25, 0.35]);
        assert!(!matched(&r, &opts).eligible());
    }

    #[test]
    fn distinct_captures_in_one_mixed_unit_arent_independent_arms() {
        let mut r = realization();
        let mut first = image(&r.id, "1", 1, 3.0, &[0.3]);
        first.image.capture_id = Some(crate::CaptureId::Image([1; 16]));
        let mut second = image(&r.id, "2", 1, 3.0, &[0.3]);
        second.image.capture_id = Some(crate::CaptureId::Image([2; 16]));
        let keys = [first.firmware.clone(), second.firmware.clone()];
        r.images = vec![first, second];
        let support = training_support(&r, &body(), &HierOptions::default()).unwrap();
        assert_eq!(
            support.capture_counts(),
            BTreeMap::from([(keys[0].clone(), 1), (keys[1].clone(), 1)])
        );
        assert!(!support.matched_training(&keys[0], &keys[1]).eligible());
    }

    #[test]
    fn omitted_and_explicit_defaults_match_but_distinct_settings_do_not() {
        use looklab_model::realization::{ControlSupport, Support};
        let mut r = realization();
        let key = ControlKey::new("contrast").unwrap();
        r.model = Some(ControlResponseModel {
            body: r.id.body.clone(),
            epoch: r.id.epoch.get(),
            base_sim: r.id.native_sim.clone(),
            version: 1,
            controls: Vec::new(),
            interactions: Vec::new(),
            wb: Default::default(),
            exposure: Default::default(),
            support: Support {
                controls: vec![ControlSupport {
                    key: key.clone(),
                    default: ControlValue::Step(0),
                    observed: vec![ControlValue::Step(0), ControlValue::Step(1)],
                    evidence: Vec::new(),
                }],
            },
        });
        for (version, unit) in [("1", 1), ("1", 2), ("2", 3), ("2", 4)] {
            let mut tag = image(&r.id, version, unit, 3.0, &[0.3]);
            if version == "2" {
                tag.image.settings.set(key.clone(), ControlValue::Step(0));
            }
            r.images.push(tag);
        }
        let options = HierOptions::default();
        let overlap = matched(&r, &options);
        assert!(overlap.eligible());
        assert!(
            overlap
                .cell_for(
                    &r.images[2],
                    r.images[2].image.samples.in_rgb()[0].map(f64::from)
                )
                .is_some()
        );
        r.images[2]
            .image
            .settings
            .set(key.clone(), ControlValue::Step(1));
        r.images[3].image.settings.set(key, ControlValue::Step(1));
        assert!(!matched(&r, &options).eligible());
    }

    #[test]
    fn coarse_cell_does_not_imply_actual_shared_input_rows() {
        let mut r = realization();
        for (version, unit, ys) in [
            ("1", 1, &[0.25, 0.5][..]),
            ("1", 2, &[0.25, 0.5][..]),
            ("2", 3, &[0.35][..]),
            ("2", 4, &[0.35][..]),
        ] {
            r.images.push(image(&r.id, version, unit, 3.0, ys));
        }
        assert!(!matched(&r, &HierOptions::default()).eligible());
    }

    #[test]
    fn inconsistent_raw_identity_cannot_supply_opposite_firmware_arms() {
        let mut r = realization();
        for (version, unit) in [("1", 1), ("1", 2), ("2", 3), ("2", 4)] {
            r.images.push(image(&r.id, version, unit, 3.0, &[0.3]));
        }
        raw_group(&mut r.images[0], 1);
        raw_group(&mut r.images[2], 1);
        assert_eq!(matched(&r, &HierOptions::default()).counts(), [1, 1]);
    }

    #[test]
    fn neutral_cell_has_no_hue_split() {
        let r = realization();
        let tag = image(&r.id, "1", 1, 3.0, &[0.3]);
        let [x, y, z] = tag.image.samples.in_rgb()[0].map(f64::from);
        let (left, a) = coordinates(&body(), &tag, [x * 0.999, y, z]).unwrap();
        let (right, b) = coordinates(&body(), &tag, [x * 1.001, y, z]).unwrap();
        assert_eq!(left, right);
        assert_eq!(a[1], 0.0);
        assert_eq!(b[1], 0.0);
        let mut colored = LookInput::new(Xyz::new(x, y, z));
        colored.c_in = NEUTRAL_C + 1.0;
        colored.h_in = 15.0;
        let (colored_left, _) = input_bin(&colored);
        colored.h_in = 195.0;
        let (colored_right, _) = input_bin(&colored);
        assert_ne!(left, colored_left);
        assert_ne!(colored_left, colored_right);
    }

    #[test]
    fn reserve_is_independent_of_training_and_exact_scope() {
        let mut r = realization();
        for (version, unit) in [("1", 1), ("1", 2), ("2", 3), ("2", 4)] {
            r.images.push(image(&r.id, version, unit, 3.0, &[0.3]));
        }
        let mut reserved = vec![r.images[0].clone()];
        for (version, unit) in [("1", 5), ("1", 6), ("2", 7), ("2", 8)] {
            reserved.push(image(&r.id, version, unit, 3.0, &[0.3]));
        }
        let mut opts = HierOptions::default();
        opts.reserved_holdouts.push(ReservedRealization {
            realization: r.id.clone(),
            units: reserved
                .iter()
                .filter_map(|tag| tag.image.holdout_group)
                .collect(),
            images: reserved,
        });
        let support = training_support(&r, &body(), &opts).unwrap();
        let reserve = heldout_support(&r, &body(), &opts).unwrap();
        let reference = &r.images[0].firmware;
        let other = &r.images[2].firmware;
        let training = support.matched_training(reference, other);
        assert_eq!(training.counts(), [1, 2]);
        assert_eq!(reserve.matched_training(reference, other).counts(), [2, 2]);
        assert_eq!(
            reserve
                .matched_reserve(reference, other, &training)
                .counts(),
            [2, 2]
        );
        for (index, (version, unit)) in [("1", 5), ("1", 6), ("2", 7), ("2", 8)]
            .into_iter()
            .enumerate()
        {
            opts.reserved_holdouts[0].images[index + 1] = image(&r.id, version, unit, 4.0, &[0.3]);
        }
        let reserve = heldout_support(&r, &body(), &opts).unwrap();
        assert!(reserve.matched_training(reference, other).eligible());
        assert_eq!(
            reserve
                .matched_reserve(reference, other, &training)
                .counts(),
            [0, 0]
        );
        opts.reserved_holdouts[0].realization.native_sim = SimKey::new("another").unwrap();
        assert!(
            heldout_support(&r, &body(), &opts)
                .unwrap()
                .counts()
                .is_empty()
        );
    }
}
