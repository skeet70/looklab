// SPDX-License-Identifier: AGPL-3.0-or-later
//! Local contribution flow and payload inspector ([docs/08 §4](../../../docs/08-ui.md)).

use leptos::html::Canvas;
use leptos::prelude::*;
use leptos::task::spawn_local;
use looklab_meta::DrPriorityEvidence;
use looklab_meta::ParsedMetadata;
use looklab_prep::LocalImageKey;
use looklab_upload::{
    CardDeclaration, ContributionKind, DEFAULT_MAX_BATCHES, DEFAULT_MAX_IMAGES, FirmwareId,
    FirmwareVersion, MonochromeAuthorization, RenderClass, RenderTag, SettingSource,
};
use looklab_wasm::coverage::{CoverageMap, SampleInspector};
use looklab_wasm::prep::ModuleFunction;
use looklab_wasm::{
    CardCheckError, ControlSetting, GroupSettings, IntentChoice, ManualConfirmationEnvelope,
    PairingPlan, PrepSummary, PreparedImageView, begin_prepare_request, check_card,
    decode_prepare_stage_reply, decode_sample_jpeg_reply, finish_prepare_request, inspect_metadata,
    module_fn_id, observe_jpeg_request, prefill_settings_parsed, sample_jpeg_request,
    serial_ascii_from_metadata,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

use wasm_bindgen::JsCast;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

use super::bounties::{Impact, WantedCards};
use super::contribution_send::{self, ApprovedBatch, SendControl, SendJournal};
use super::manual_confirm::ManualConfirmationPanel;
use crate::data;
use crate::files::{
    ConsentGuard, ContributionDraftStore, DraftFile, LocalFile, PreparedBlob, download,
    draft_file_entries, read_draft_file, scan_metadata, selected_files,
};
use crate::ui::{Dialog, Disclosure, DropZone, StepIndex, Stepper, WizardStep};
use crate::worker::{PrepWorker, default_worker_count, max_worker_count};
use crate::{idb, webauthn};

const PRIOR_VERSION: u32 = 1;

/// Shown for a B&W render whose batch did not select monochrome model development.
const MONOCHROME_UNSELECTED: &str =
    "B&W render left out: monochrome model development is not selected for this batch";

/// Identifies one upload manifest within a drop.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub(crate) struct BatchId(pub(super) u64);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RenderFile(LocalImageKey);

impl RenderFile {
    fn new(name: &str) -> Option<Self> {
        let key = LocalImageKey::new(name)?;
        (key.kind() == looklab_prep::FileKind::Jpeg).then_some(Self(key))
    }

    fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl serde::Serialize for RenderFile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for RenderFile {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let name = <String as serde::Deserialize>::deserialize(deserializer)?;
        Self::new(&name).ok_or_else(|| serde::de::Error::custom("expected a JPEG file name"))
    }
}

/// The manifest fields the confirm step edits; one set per batch.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct GroupFields {
    pub(crate) body: String,
    pub(crate) firmware: String,
    pub(crate) sim: String,
    pub(crate) controls: String,
    pub(crate) recipe: bool,
    pub(crate) target: String,
    pub(crate) card: bool,
    pub(crate) card_firmware_id: String,
    pub(crate) card_firmware_version: String,
    /// The contributor selected this batch's B&W renders for monochrome model development.
    pub(crate) monochrome_opt_in: bool,
}

/// One manifest: renders sharing a body, firmware version, look and settings.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct ContributionGroup {
    pub(crate) id: BatchId,
    pub(crate) raws: Vec<String>,
    pub(crate) renders: Vec<RenderFile>,
    pub(crate) fields: GroupFields,
    pub(crate) serial_opt_in: bool,
    pub(crate) malformed: bool,
    #[serde(default)]
    pub(crate) camera_ready: bool,
    pub(crate) blocked: Option<String>,
    pub(crate) unavailable: Vec<String>,
    pub(crate) notes: Vec<String>,
    /// Controls the makernotes reproduced; every other control in the settings is declared.
    pub(crate) reproduced: Vec<(String, i64)>,
    /// Look-affecting controls the schema maps from no tag; each needs a declared value.
    pub(crate) unmapped: Vec<String>,
    /// The schema's normalized family for this batch's native sim.
    pub(crate) family: Option<looklab_schema::LookId>,
    /// The normalized filter for a monochrome family; Sepia carries toning, not a filter.
    pub(crate) mono_filter: Option<looklab_schema::MonoFilter>,
    /// The batch's renders the schema classifies as monochrome.
    pub(crate) monochrome: Vec<looklab_wasm::MonochromeRender>,
    /// Other chunks of the same camera/firmware/look/settings group.
    #[serde(default)]
    pub(crate) siblings: Vec<BatchId>,
    /// Explicit contributor choice to leave this unresolved batch out of preparation and send.
    #[serde(default)]
    pub(crate) excluded_unresolved: Option<String>,
    pub(crate) dr_priority: Option<DrPriorityEvidence>,
}

/// The batches one drop uploads.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct BatchSet {
    groups: Vec<ContributionGroup>,
    next: u64,
}

fn active_bodies(set: &BatchSet) -> BTreeSet<String> {
    set.groups()
        .iter()
        .filter(|group| group.is_sent())
        .map(|group| group.fields.body.clone())
        .filter(|body| !body.is_empty())
        .collect()
}

/// A setting the batch needs but whose entered value is missing or not one the
/// camera allows.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MissingField {
    key: String,
    /// The schema's allowed values, empty when the schema is not loaded.
    choices: String,
}

/// A batch that cannot be processed until its required settings are valid.
#[derive(Clone, Debug, PartialEq, Eq)]
struct MissingRequired {
    batch: BatchId,
    fields: Vec<MissingField>,
    /// Lines the settings parser or the schema rejects.
    problems: Vec<String>,
}

impl MissingRequired {
    fn reason(&self) -> String {
        let mut reasons = self
            .fields
            .iter()
            .map(|field| format!("{} needs a valid value", control_label(&field.key)))
            .collect::<Vec<_>>();
        reasons.extend(self.problems.iter().cloned());
        format!("Batch {} left out: {}", self.batch.0, reasons.join("; "))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ControlValidation {
    entries: Vec<MenuSetting>,
    fields: Vec<MissingField>,
    problems: Vec<String>,
}

impl ControlValidation {
    fn blocked(&self) -> bool {
        !self.fields.is_empty() || !self.problems.is_empty()
    }
}

fn control_for<'a>(
    schema: Option<&'a looklab_schema::ControlSchema>,
    firmware: &str,
    key: &str,
) -> Option<&'a looklab_schema::Control> {
    let schema = schema?;
    // No parseable firmware yet: the form shows the first epoch's controls.
    let epoch = schema
        .resolve_firmware(firmware)
        .map(|resolved| resolved.epoch)
        .or_else(|| schema.epochs.first())?;
    epoch
        .controls
        .iter()
        .find(|control| control.key.as_str() == key)
}

/// Whether a step index names a value the schema admits.
fn step_allowed(control: &looklab_schema::Control, step: i64) -> bool {
    match control.kind {
        looklab_schema::ControlType::Enum => control
            .values
            .as_ref()
            .is_some_and(|values| step >= 0 && (step as usize) < values.len()),
        looklab_schema::ControlType::Bool => step == 0 || step == 1,
        looklab_schema::ControlType::Int | looklab_schema::ControlType::Decimal => {
            control.steps().contains(&step)
        }
    }
}

/// The values the camera allows for a control, in menu order.
fn control_choices(control: &looklab_schema::Control) -> String {
    match control.kind {
        looklab_schema::ControlType::Enum => control
            .values
            .iter()
            .flatten()
            .map(|value| enum_value_label(value.as_str()))
            .collect::<Vec<_>>()
            .join(", "),
        looklab_schema::ControlType::Bool => "On or Off".to_owned(),
        looklab_schema::ControlType::Int | looklab_schema::ControlType::Decimal => {
            match (&control.range, control.step) {
                (Some(range), Some(step)) => {
                    format!("{} to {} in steps of {step}", range.min, range.max)
                }
                (Some(range), None) => format!("{} to {}", range.min, range.max),
                (None, _) => "any value".to_owned(),
            }
        }
    }
}

/// Parses every settings line strictly, so the gate and Send agree on what the
/// technical editor carries.
fn priority_disabled(key: &str) -> bool {
    matches!(key, "dynamic_range" | "highlight_tone" | "shadow_tone")
}

fn validate_controls(
    controls: &str,
    unmapped: &[String],
    reproduced: &[(String, i64)],
    schema: Option<&looklab_schema::ControlSchema>,
    firmware: &str,
) -> ControlValidation {
    let mut validation = ControlValidation::default();
    let mut seen = HashSet::new();
    for line in controls
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
    {
        match parse_control_line(line) {
            Ok(entry) => {
                if !seen.insert(entry.key.as_str().to_owned()) {
                    validation
                        .problems
                        .push(format!("{}: entered more than once", entry.key));
                }
                validation.entries.push(entry);
            }
            Err(message) => validation.problems.push(message),
        }
    }
    let field = |key: &str| MissingField {
        key: key.to_owned(),
        choices: control_for(schema, firmware, key).map_or_else(String::new, control_choices),
    };
    let mut required = Vec::new();
    for key in unmapped {
        required.push(key.clone());
    }
    for (key, _) in reproduced {
        if !required.iter().any(|known| known == key) {
            required.push(key.clone());
        }
    }
    for key in &required {
        match validation
            .entries
            .iter()
            .find(|entry| entry.key.as_str() == key.as_str())
        {
            None => validation.fields.push(field(key)),
            Some(entry) => {
                if let Some(control) = control_for(schema, firmware, key)
                    && !step_allowed(control, entry.step)
                {
                    validation.fields.push(field(key));
                }
            }
        }
    }
    if schema.is_some() {
        for entry in &validation.entries {
            let Some(control) = control_for(schema, firmware, entry.key.as_str()) else {
                validation
                    .problems
                    .push(format!("{}: not a control on this camera", entry.key));
                continue;
            };
            if !step_allowed(control, entry.step)
                && !validation
                    .fields
                    .iter()
                    .any(|field| field.key == entry.key.as_str())
            {
                validation.fields.push(field(entry.key.as_str()));
            }
        }
    }
    validation
}

fn reject_priority_controls(
    mut validation: ControlValidation,
    priority: Option<DrPriorityEvidence>,
) -> ControlValidation {
    if priority.is_some() {
        validation
            .fields
            .retain(|field| !priority_disabled(&field.key));
    }
    if priority.is_some()
        && validation
            .entries
            .iter()
            .any(|entry| priority_disabled(entry.key.as_str()))
    {
        validation.problems.push(
            "DR-P overrides Dynamic Range, Highlight and Shadow Tone; remove those settings."
                .to_owned(),
        );
    }
    validation
}

/// Reproduced settings describe the render that is already on disk; changing
/// an entered value cannot make an unsupported spatial effect disappear.
fn spatial_problems<'a>(
    group: &'a ContributionGroup,
    schema: Option<&'a looklab_schema::ControlSchema>,
    entries: &'a [MenuSetting],
) -> impl Iterator<Item = String> + 'a {
    group
        .reproduced
        .iter()
        .map(|(key, step)| (key.as_str(), *step))
        .chain(entries.iter().filter_map(move |entry| {
            let key = entry.key.as_str();
            (!group
                .reproduced
                .iter()
                .any(|(known, step)| known == key && *step == entry.step))
            .then_some((key, entry.step))
        }))
        .filter_map(move |(key, step)| {
            if group.is_monochrome() {
                return None;
            }
            let control = control_for(schema, &group.fields.firmware, key)?;
            if !step_allowed(control, step) || control.spatial_step_tolerated(step) {
                return None;
            }
            let value = match control.scalar_at(step)? {
                looklab_schema::ScalarValue::Number(value) => rational_text(value),
                looklab_schema::ScalarValue::Text(value) => enum_value_label(&value),
                looklab_schema::ScalarValue::Bool(true) => "On".to_owned(),
                looklab_schema::ScalarValue::Bool(false) => "Off".to_owned(),
            };
            Some(format!(
                "{} {value} is a valid camera setting but is not currently usable by spatially independent colour fitting. Leave out these renders and retain the rest.",
                control_label(key)
            ))
        })
}

/// The included batches with missing, invalid or currently unsupported
/// settings, in batch order.
///
/// B&W batches without monochrome model development consent do not block the
/// step. Consented B&W batches defer spatial effects instead of rejecting them.
fn missing_required_values(
    set: &BatchSet,
    catalog: Option<&GroupCatalog>,
    schema_attempted: bool,
) -> Vec<MissingRequired> {
    required_values_missing(set, catalog, schema_attempted, true)
}

/// Historical prepared drafts can still send unchanged unconditionally with
/// respect to the new spatial preflight; the server rejects unsupported
/// batches and the sender continues with the remaining ones.
fn missing_required_values_for_prepared(
    set: &BatchSet,
    catalog: Option<&GroupCatalog>,
    schema_attempted: bool,
) -> Vec<MissingRequired> {
    required_values_missing(set, catalog, schema_attempted, false)
}

fn required_values_missing(
    set: &BatchSet,
    catalog: Option<&GroupCatalog>,
    schema_attempted: bool,
    check_spatial: bool,
) -> Vec<MissingRequired> {
    set.groups()
        .iter()
        .filter(|group| group.is_sent())
        .filter_map(|group| {
            let schema = catalog.and_then(|catalog| catalog.schema_for(group));
            if schema.is_some_and(looklab_schema::ControlSchema::needs_mapping) {
                return None;
            }
            let validation = validate_controls(
                &group.fields.controls,
                &group.unmapped,
                &group.reproduced,
                schema,
                &group.fields.firmware,
            );
            let validation = reject_priority_controls(validation, group.dr_priority);
            let mut problems = validation.problems;
            if check_spatial {
                problems.extend(spatial_problems(group, schema, &validation.entries));
            }
            if schema_attempted
                && group.camera_ready
                && schema.is_none()
                && !group.fields.body.is_empty()
            {
                problems.push(format!(
                    "Camera {} settings did not load. Reload the page to try again.",
                    group.fields.body
                ));
            }
            if !validation.fields.is_empty() || !problems.is_empty() {
                Some(MissingRequired {
                    batch: group.id,
                    fields: validation.fields,
                    problems,
                })
            } else {
                None
            }
        })
        .collect()
}

fn control_label(key: &str) -> String {
    match key {
        "highlight_tone" => "Highlight tone",
        "shadow_tone" => "Shadow tone",
        "color" => "Color",
        "sharpness" => "Sharpness",
        "noise_reduction" => "Noise reduction",
        "dynamic_range" => "Dynamic range",
        "white_balance" => "White balance",
        "wb_shift_r" => "WB shift R",
        "wb_shift_b" => "WB shift B",
        "exposure_compensation" => "Exposure compensation",
        "color_chrome_effect" => "Color Chrome effect",
        "color_chrome_fx_blue" => "Color Chrome FX Blue",
        "grain" => "Grain",
        "grain_size" => "Grain size",
        "clarity" => "Clarity",
        "mono_filter" => "Monochrome filter",
        "bw_adjustment" => "BW adjustment",
        "bw_magenta_green" => "BW magenta green",
        _ => {
            return key
                .split('_')
                .enumerate()
                .map(|(index, word)| {
                    if word.is_empty() {
                        return String::new();
                    }
                    if matches!(
                        word,
                        "wb" | "ev" | "iso" | "bw" | "fx" | "mg" | "crm" | "wc"
                    ) {
                        return word.to_uppercase();
                    }
                    let mut chars = word.chars();
                    let first = chars.next().unwrap_or_default();
                    let rest = chars.flat_map(char::to_lowercase).collect::<String>();
                    if index == 0 {
                        first.to_uppercase().chain(rest.chars()).collect()
                    } else {
                        format!("{first}{rest}")
                    }
                })
                .collect::<Vec<_>>()
                .join(" ");
        }
    }
    .to_owned()
}

/// The camera menu's wording for an enum value.
fn enum_value_label(value: &str) -> String {
    value
        .split('_')
        .map(|word| {
            if word.len() > 2
                && word.starts_with("dr")
                && word[2..].bytes().all(|byte| byte.is_ascii_digit())
            {
                return format!("DR{}", &word[2..]);
            }
            if matches!(
                word,
                "wb" | "ev" | "iso" | "bw" | "fx" | "mg" | "crm" | "wc"
            ) {
                return word.to_uppercase();
            }
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first
                    .to_uppercase()
                    .chain(chars.flat_map(char::to_lowercase))
                    .collect::<String>(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn unmapped_field_id(batch: BatchId, key: &str) -> String {
    format!("unmapped-{}-{key}", batch.0)
}

/// The rows that need a value: unreadable settings plus reproduced settings a
/// draft or the technical editor removed.
fn setting_rows(group: &ContributionGroup) -> Vec<String> {
    let entered = menu_settings(&group.fields.controls);
    let mut rows = group.unmapped.clone();
    for (key, _) in &group.reproduced {
        if !entered
            .iter()
            .any(|entry| entry.key.as_str() == key.as_str())
            && !rows.iter().any(|known| known == key)
        {
            rows.push(key.clone());
        }
    }
    if group.dr_priority.is_some() {
        rows.retain(|key| !priority_disabled(key));
    }
    rows
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MonochromeConsent {
    None,
    Partial,
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct MonochromeTally {
    total: usize,
    included: usize,
}

impl MonochromeTally {
    fn excluded(self) -> usize {
        self.total - self.included
    }

    fn consent(self) -> MonochromeConsent {
        match self.included {
            0 => MonochromeConsent::None,
            included if included == self.total => MonochromeConsent::All,
            _ => MonochromeConsent::Partial,
        }
    }
}

impl BatchSet {
    fn from_groups(groups: Vec<ContributionGroup>) -> Self {
        let next = groups.iter().map(|group| group.id.0).max().unwrap_or(0);
        Self { groups, next }
    }

    /// Splits renders by body, firmware version, look, settings and card declaration,
    /// keeping each batch within the image limit and a RAW's re-renders together when they fit.
    fn from_readings(readings: &[PairReading]) -> Self {
        let mut order: Vec<GroupKey> = Vec::new();
        let mut by_key: HashMap<GroupKey, Vec<&PairReading>> = HashMap::new();
        for reading in readings {
            if reading.exclusion.is_some() {
                continue;
            }
            let key = reading.key();
            if !by_key.contains_key(&key) {
                order.push(key.clone());
            }
            by_key.entry(key).or_default().push(reading);
        }
        let mut set = Self::default();
        for key in order {
            let list = by_key.remove(&key).unwrap_or_default();
            let mut chunks: Vec<Vec<&PairReading>> = Vec::new();
            let mut current: Vec<&PairReading> = Vec::new();
            let mut index = 0;
            while index < list.len() {
                let raw = &list[index].raw;
                let mut end = index;
                while end < list.len() && &list[end].raw == raw {
                    end += 1;
                }
                for segment in list[index..end].chunks(DEFAULT_MAX_IMAGES) {
                    if !current.is_empty() && current.len() + segment.len() > DEFAULT_MAX_IMAGES {
                        chunks.push(std::mem::take(&mut current));
                    }
                    current.extend_from_slice(segment);
                }
                index = end;
            }
            if !current.is_empty() {
                chunks.push(current);
            }
            let mut ids = Vec::new();
            for chunk in chunks {
                let id = set.allocate();
                ids.push(id);
                let mut group = ContributionGroup::from_reading(id, chunk[0]);
                for reading in &chunk[1..] {
                    if !group.raws.contains(&reading.raw) {
                        group.raws.push(reading.raw.clone());
                    }
                    group.renders.push(reading.render.clone());
                    group.absorb(reading);
                }
                set.groups.push(group);
            }
            for id in &ids {
                if let Some(group) = set.groups.iter_mut().find(|group| group.id == *id) {
                    group.siblings = ids
                        .iter()
                        .copied()
                        .filter(|sibling| sibling != id)
                        .collect();
                }
            }
        }
        set
    }

    /// One batch covering every pair, for flows that send no batch fields.
    fn covering(pairing: &PairingPlan) -> Self {
        let mut set = Self::default();
        if !pairing.groups.is_empty() {
            let id = set.allocate();
            set.groups.push(ContributionGroup {
                id,
                raws: pairing.groups.iter().map(|pair| pair.raw.clone()).collect(),
                renders: pairing
                    .groups
                    .iter()
                    .flat_map(|pair| &pair.jpegs)
                    .filter_map(|name| RenderFile::new(name))
                    .collect(),
                ..ContributionGroup::default()
            });
        }
        set
    }

    fn allocate(&mut self) -> BatchId {
        self.next += 1;
        BatchId(self.next)
    }

    pub(crate) fn groups(&self) -> &[ContributionGroup] {
        &self.groups
    }

    fn sendable_count(&self) -> usize {
        self.groups.iter().filter(|group| group.is_sent()).count()
    }

    fn unresolved_counts(&self) -> (usize, usize) {
        self.groups
            .iter()
            .filter(|group| group.excluded_unresolved.is_some())
            .fold((0, 0), |(batches, renders), group| {
                (batches + 1, renders + group.renders.len())
            })
    }

    fn leave_unresolved(&mut self, missing: &[MissingRequired]) {
        for unresolved in missing {
            if let Some(group) = self
                .groups
                .iter_mut()
                .find(|group| group.id == unresolved.batch && group.is_sent())
            {
                group.excluded_unresolved = Some(unresolved.reason());
            }
        }
    }

    fn restore_unresolved(&mut self) {
        for group in &mut self.groups {
            group.excluded_unresolved = None;
        }
    }

    fn unresolved_rows(&self) -> Vec<FailureRow> {
        self.groups
            .iter()
            .filter_map(|group| {
                group
                    .excluded_unresolved
                    .as_ref()
                    .map(|reason| (group, reason))
            })
            .flat_map(|(group, reason)| {
                group.renders.iter().map(move |render| FailureRow {
                    name: render.as_str().to_owned(),
                    message: reason.clone(),
                    kind: FailureKind::Other,
                })
            })
            .collect()
    }

    pub(crate) fn get(&self, id: BatchId) -> Option<&ContributionGroup> {
        self.groups.iter().find(|group| group.id == id)
    }

    pub(crate) fn batch_of(&self, render: &RenderFile) -> Option<BatchId> {
        self.groups
            .iter()
            .find(|group| group.renders.contains(render))
            .map(|group| group.id)
    }

    fn update(&mut self, id: BatchId, edit: impl Fn(&mut ContributionGroup)) {
        let Some(siblings) = self
            .groups
            .iter()
            .find(|group| group.id == id)
            .map(|group| group.siblings.clone())
        else {
            return;
        };
        let mut targets = vec![id];
        targets.extend(siblings);
        for target in targets {
            if let Some(group) = self.groups.iter_mut().find(|group| group.id == target) {
                edit(group);
            }
        }
    }

    fn set_serial(&mut self, id: BatchId, opt_in: bool) {
        self.update(id, |group| {
            group.serial_opt_in = opt_in && group.dr_priority.is_none()
        });
    }

    fn set_body_draft(&mut self, id: BatchId, body: String) {
        self.update(id, |group| group.fields.body = body.clone());
    }

    fn set_body(&mut self, id: BatchId, body: String) {
        self.update(id, |group| {
            group.fields.body = body.clone();
            group.camera_ready = false;
            group.blocked = None;
            group.fields.sim.clear();
            group.fields.controls.clear();
            group.reproduced.clear();
            group.unmapped.clear();
            group.unavailable.clear();
            group.family = None;
            group.mono_filter = None;
            group.monochrome.clear();
            group.notes.clear();
        });
    }

    fn monochrome_tally(&self) -> MonochromeTally {
        self.groups
            .iter()
            .filter(|group| group.is_monochrome() && group.excluded_unresolved.is_none())
            .fold(MonochromeTally::default(), |tally, group| {
                let renders = group.monochrome_renders();
                MonochromeTally {
                    total: tally.total + renders,
                    included: tally.included
                        + if group.fields.monochrome_opt_in {
                            renders
                        } else {
                            0
                        },
                }
            })
    }

    fn set_monochrome_consent(&mut self, selected: bool) {
        for group in &mut self.groups {
            group.fields.monochrome_opt_in = selected && group.is_monochrome();
        }
    }

    /// Ends the upload so the next drop starts over, with serial sending off.
    fn finish(&mut self) {
        self.groups.clear();
        self.next = 0;
    }
}

impl ContributionGroup {
    fn from_reading(id: BatchId, reading: &PairReading) -> Self {
        let mut group = Self {
            id,
            raws: vec![reading.raw.clone()],
            renders: vec![reading.render.clone()],
            fields: GroupFields {
                body: reading.body.clone(),
                firmware: reading.firmware.clone(),
                sim: reading.sim.clone().unwrap_or_default(),
                controls: reading.controls_text(),
                recipe: false,
                target: String::new(),
                card: reading.card.is_some(),
                monochrome_opt_in: false,
                card_firmware_id: reading
                    .card
                    .as_ref()
                    .map(|tag| tag.firmware_id.as_str().to_owned())
                    .unwrap_or_default(),
                card_firmware_version: reading
                    .card
                    .as_ref()
                    .map(|tag| tag.firmware_version.as_str().to_owned())
                    .unwrap_or_default(),
            },
            serial_opt_in: false,
            malformed: reading.malformed,
            camera_ready: reading.ready,
            blocked: reading.blocked.clone(),
            unavailable: Vec::new(),
            notes: Vec::new(),
            reproduced: reading.controls.clone(),
            unmapped: Vec::new(),
            family: reading.family.clone(),
            mono_filter: reading.mono_filter,
            monochrome: reading
                .monochrome
                .iter()
                .filter(|render| render.file == reading.render.as_str())
                .cloned()
                .collect(),
            siblings: Vec::new(),
            excluded_unresolved: None,
            dr_priority: reading.dr_priority,
        };
        group.absorb(reading);
        group
    }

    fn absorb(&mut self, reading: &PairReading) {
        self.malformed |= reading.malformed;
        self.camera_ready |= reading.ready;
        if self.blocked.is_none() {
            self.blocked = reading.blocked.clone();
        }
        if self.family.is_none() {
            self.family = reading.family.clone();
        }
        if self.mono_filter.is_none() {
            self.mono_filter = reading.mono_filter;
        }
        for render in &reading.monochrome {
            if render.file == reading.render.as_str()
                && !self
                    .monochrome
                    .iter()
                    .any(|known| known.file == render.file)
            {
                self.monochrome.push(render.clone());
            }
        }
        for key in &reading.unmapped {
            if !self.unmapped.contains(key) {
                self.unmapped.push(key.clone());
            }
        }
        for reason in &reading.unavailable {
            if !self.unavailable.contains(reason) {
                self.unavailable.push(reason.clone());
            }
        }
        if let Some(note) = &reading.note {
            let note = format!("{}: {note}", reading.raw);
            if !self.notes.contains(&note) {
                self.notes.push(note);
            }
        }
    }

    /// The batch's own renders the schema classifies as monochrome.
    fn monochrome_renders(&self) -> usize {
        self.renders
            .iter()
            .filter(|render| {
                self.monochrome
                    .iter()
                    .any(|known| known.file == render.as_str())
            })
            .count()
    }

    fn is_monochrome(&self) -> bool {
        self.monochrome_renders() > 0
    }

    /// A batch the upload will send: it has renders, is not explicitly left out,
    /// and has consent if it contains B&W renders.
    fn is_sent(&self) -> bool {
        self.excluded_unresolved.is_none()
            && !self.renders.is_empty()
            && !(self.is_monochrome() && !self.fields.monochrome_opt_in)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct CameraKey {
    make: Option<String>,
    model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GroupKey {
    camera: Option<CameraKey>,
    firmware: Option<looklab_upload::FirmwareVersionString>,
    sim: Option<String>,
    render_class: looklab_upload::RenderClass,
    controls: Vec<(String, i64)>,
    card: Option<RenderTag>,
    malformed: bool,
    unresolved_render: Option<RenderFile>,
    dr_priority: Option<(Option<u16>, Option<u16>, Option<u16>)>,
}

/// One JPEG's rendering settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PairReading {
    pub(crate) raw: String,
    pub(crate) render: RenderFile,
    pub(crate) camera: Option<CameraKey>,
    pub(crate) body: String,
    pub(crate) epoch: Option<u32>,
    pub(crate) firmware: String,
    pub(crate) sim: Option<String>,
    pub(crate) controls: Vec<(String, i64)>,
    pub(crate) unavailable: Vec<String>,
    pub(crate) unmapped: Vec<String>,
    pub(crate) card: Option<RenderTag>,
    pub(crate) malformed: bool,
    pub(crate) ready: bool,
    pub(crate) blocked: Option<String>,
    pub(crate) render_class: looklab_upload::RenderClass,
    pub(crate) family: Option<looklab_schema::LookId>,
    pub(crate) mono_filter: Option<looklab_schema::MonoFilter>,
    pub(crate) monochrome: Vec<looklab_wasm::MonochromeRender>,
    pub(crate) note: Option<String>,
    /// Set when the JPEG is not a camera render and must not enter a batch.
    pub(crate) exclusion: Option<FailureRow>,
    pub(crate) dr_priority: Option<DrPriorityEvidence>,
}

impl PairReading {
    fn key(&self) -> GroupKey {
        GroupKey {
            camera: self.camera.clone(),
            firmware: looklab_upload::FirmwareVersionString::new(&self.firmware).ok(),
            sim: self.sim.clone(),
            render_class: self.render_class,
            controls: self.controls.clone(),
            card: self.card.clone(),
            malformed: self.malformed,
            dr_priority: self
                .dr_priority
                .map(|e| (e.selector, e.auto_strength, e.fixed_strength)),
            unresolved_render: (self.epoch.is_none() || self.sim.is_none())
                .then(|| self.render.clone()),
        }
    }

    fn controls_text(&self) -> String {
        self.controls
            .iter()
            .map(|(key, step)| format!("{key}={step}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Identifies one prefill request, so a slower earlier answer cannot replace a newer one.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PrefillTicket {
    raw: String,
    epoch: u64,
    token: u64,
}

/// Tracks which prefill answer is current, per file and per drop.
#[derive(Debug, Default)]
pub(crate) struct PrefillLedger {
    epoch: u64,
    next: u64,
    latest: HashMap<String, (u64, u64)>,
}

impl PrefillLedger {
    /// Starts a new drop; every answer from an earlier one is stale.
    fn reset(&mut self) -> u64 {
        self.epoch += 1;
        self.next = 0;
        self.latest.clear();
        self.epoch
    }

    fn begin(&mut self, epoch: u64, raw: &str) -> PrefillTicket {
        if epoch != self.epoch {
            return PrefillTicket {
                raw: raw.to_owned(),
                epoch,
                token: 0,
            };
        }
        self.next += 1;
        self.latest.insert(raw.to_owned(), (epoch, self.next));
        PrefillTicket {
            raw: raw.to_owned(),
            epoch,
            token: self.next,
        }
    }

    fn accept(&self, ticket: &PrefillTicket) -> bool {
        self.epoch == ticket.epoch
            && ticket.token != 0
            && self.latest.get(&ticket.raw) == Some(&(ticket.epoch, ticket.token))
    }

    fn is_current(&self, epoch: u64) -> bool {
        self.epoch == epoch
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ContributionDraft {
    #[serde(default)]
    files: Vec<DraftFile>,
    #[serde(default)]
    batches: Vec<ContributionGroup>,
    #[serde(default)]
    version: u32,
    #[serde(default)]
    snapshot_version: Option<u64>,
}

/// Legacy drafts kept every sample blob as a JSON integer array.
#[derive(serde::Deserialize)]
struct LegacyPreparedDraft {
    groups: Vec<StoredPreparedGroup>,
    seeds: Vec<SeedRow>,
    failures: Vec<FailureRow>,
}

const PREPARED_DRAFT_VERSION: u32 = 2;

#[derive(serde::Serialize, serde::Deserialize)]
struct PreparedHeader {
    version: u32,
    group_count: u32,
    seeds: Vec<SeedRow>,
    failures: Vec<FailureRow>,
}

struct RestoredPrepared {
    groups: Vec<ProcessedGroup>,
    seeds: Vec<SeedRow>,
    failures: Vec<FailureRow>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DraftPreparedGroup {
    raw: String,
    renders: Vec<RenderFile>,
    images: Vec<PreparedImageView>,
    bytes_in: u64,
    millis: f64,
    memory: u64,
}

// Exact V1 postcard layout; only used to resume an already approved journal.
#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
struct LegacyBinaryImage {
    blob: Vec<u8>,
    metadata: looklab_upload::ManifestMetadata,
    removed: Vec<String>,
    rerender_group: Option<[u8; 16]>,
    alignment: looklab_wasm::AlignmentSummary,
}

#[derive(serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
struct LegacyBinaryGroup {
    raw: String,
    renders: Vec<RenderFile>,
    images: Vec<LegacyBinaryImage>,
    bytes_in: u64,
    millis: f64,
    memory: u64,
}

impl From<LegacyBinaryGroup> for DraftPreparedGroup {
    fn from(old: LegacyBinaryGroup) -> Self {
        Self {
            raw: old.raw,
            renders: old.renders,
            images: old
                .images
                .into_iter()
                .map(|image| PreparedImageView {
                    blob: image.blob,
                    metadata: image.metadata,
                    removed: image.removed,
                    rerender_group: image.rerender_group,
                    alignment: image.alignment,
                    dr_priority: None,
                })
                .collect(),
            bytes_in: old.bytes_in,
            millis: old.millis,
            memory: old.memory,
        }
    }
}

/// Convert each historical group as it is decoded, even for the old JSON
/// snapshot. Only the original JSON string and one group's decoded bytes
/// need to occupy the linear heap during that migration.
#[derive(serde::Deserialize)]
#[serde(try_from = "DraftPreparedGroup")]
struct StoredPreparedGroup {
    raw: String,
    renders: Vec<RenderFile>,
    images: Vec<PrepSummary>,
    blobs: Vec<PreparedBlob>,
    bytes_in: u64,
    millis: f64,
    memory: u64,
}

impl TryFrom<DraftPreparedGroup> for StoredPreparedGroup {
    type Error = String;

    fn try_from(group: DraftPreparedGroup) -> Result<Self, Self::Error> {
        let images = looklab_wasm::prep::summarize(&group.images);
        let blobs = group
            .images
            .into_iter()
            .map(|image| PreparedBlob::from_bytes(image.blob))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            raw: group.raw,
            renders: group.renders,
            images,
            blobs,
            bytes_in: group.bytes_in,
            millis: group.millis,
            memory: group.memory,
        })
    }
}

fn restore_prepared_group(group: DraftPreparedGroup, routing: &BatchSet) -> Option<ProcessedGroup> {
    route_prepared_group(group.try_into().ok()?, routing)
}

fn route_prepared_group(group: StoredPreparedGroup, routing: &BatchSet) -> Option<ProcessedGroup> {
    let batch = routing.batch_of(group.renders.first()?)?;
    let owner = routing.get(batch)?;
    if group.renders.len() != group.images.len()
        || group
            .renders
            .iter()
            .any(|render| routing.batch_of(render) != Some(batch))
        || !owner.is_sent()
        || !owner.raws.contains(&group.raw)
        || group
            .images
            .iter()
            .any(|image| image.dr_priority != owner.dr_priority)
    {
        return None;
    }
    Some(ProcessedGroup {
        batch,
        raw: group.raw,
        renders: group.renders,
        images: group.images,
        blobs: group.blobs,
        bytes_in: group.bytes_in,
        millis: group.millis,
        memory: group.memory,
    })
}

fn restore_legacy_prepared(text: &str, routing: &BatchSet) -> Option<RestoredPrepared> {
    let legacy: LegacyPreparedDraft = serde_json::from_str(text).ok()?;
    let groups = legacy
        .groups
        .into_iter()
        .map(|group| route_prepared_group(group, routing))
        .collect::<Option<Vec<_>>>()?;
    Some(RestoredPrepared {
        groups,
        seeds: legacy.seeds,
        failures: legacy.failures,
    })
}

/// Store one bounded binary group at a time. Only the last transaction marks
/// the complete snapshot available, together with its exact batch settings.
async fn save_prepared(
    store: StoredValue<ContributionDraftStore, LocalStorage>,
    processed: RwSignal<Vec<ProcessedGroup>, LocalStorage>,
    seeds: RwSignal<Vec<SeedRow>>,
    failures: RwSignal<Vec<FailureRow>>,
    draft: &ContributionDraft,
) -> Result<(), String> {
    let group_count =
        u32::try_from(processed.with_untracked(Vec::len)).map_err(|error| error.to_string())?;
    if group_count == 0 {
        return Err("There are no prepared photos to save.".to_owned());
    }
    let pending = store.with_value(ContributionDraftStore::begin_prepared);
    wasm_bindgen_futures::JsFuture::from(pending)
        .await
        .map_err(|error| format!("{error:?}"))?;
    for index in 0..group_count {
        let group = processed.with_untracked(|groups| groups[index as usize].clone());
        let images = prepared_images(std::iter::once(&group)).await?;
        let bytes = postcard::to_allocvec(&DraftPreparedGroup {
            raw: group.raw,
            renders: group.renders,
            images,
            bytes_in: group.bytes_in,
            millis: group.millis,
            memory: group.memory,
        })
        .map_err(|error| error.to_string())?;
        let pending = store.with_value(|store| {
            store.put_prepared_group(index, &js_sys::Uint8Array::from(bytes.as_slice()))
        });
        drop(bytes);
        wasm_bindgen_futures::JsFuture::from(pending)
            .await
            .map_err(|error| format!("{error:?}"))?;
    }
    let header = serde_json::to_string(&PreparedHeader {
        version: PREPARED_DRAFT_VERSION,
        group_count,
        seeds: seeds.get_untracked(),
        failures: failures.get_untracked(),
    })
    .map_err(|error| error.to_string())?;
    let settings = serde_json::to_string(draft).map_err(|error| error.to_string())?;
    let pending = store.with_value(|store| store.finish_prepared(group_count, &header, &settings));
    wasm_bindgen_futures::JsFuture::from(pending)
        .await
        .map_err(|error| format!("{error:?}"))?;
    Ok(())
}

/// Retry only captures with an alignment omission or fatal capture failure.
fn retry_pairing(pairing: &PairingPlan, failures: &[FailureRow]) -> PairingPlan {
    let mut retry = pairing.clone();
    retry
        .groups
        .retain(|pair| is_retry_affected(pair, failures));
    retry
}

fn is_retry_affected(pair: &looklab_wasm::PairGroup, failures: &[FailureRow]) -> bool {
    failures.iter().any(|row| {
        row.name == pair.raw
            || (row.kind == FailureKind::Alignment && pair.jpegs.contains(&row.name))
    })
}

struct RetryPrepared {
    snapshot: RestoredPrepared,
    sources: Vec<Option<u32>>,
    replaced: usize,
}

fn merge_retry(
    old: RestoredPrepared,
    fresh: RestoredPrepared,
    pairing: &PairingPlan,
) -> RetryPrepared {
    // A failed retry cannot erase previously prepared renders. Never mix
    // old and new samples within a RAW: they may use different positions.
    let replaced: HashSet<_> = pairing
        .groups
        .iter()
        .filter(|pair| {
            let renders: HashSet<_> = fresh
                .groups
                .iter()
                .filter(|group| group.raw == pair.raw)
                .flat_map(|group| &group.renders)
                .collect();
            !renders.is_empty()
                && old
                    .groups
                    .iter()
                    .filter(|group| group.raw == pair.raw)
                    .flat_map(|group| &group.renders)
                    .all(|render| renders.contains(render))
        })
        .map(|pair| pair.raw.as_str())
        .collect();
    // Keep old group positions where possible so unchanged chunks need no
    // IndexedDB read or write. A recovered entirely omitted capture appends.
    let mut replacements = HashMap::<String, Vec<ProcessedGroup>>::new();
    for group in fresh.groups {
        if replaced.contains(group.raw.as_str()) {
            replacements
                .entry(group.raw.clone())
                .or_default()
                .push(group);
        }
    }
    let mut groups = Vec::new();
    let mut sources = Vec::new();
    for (index, group) in old.groups.into_iter().enumerate() {
        if !replaced.contains(group.raw.as_str()) {
            groups.push(group);
            sources.push(Some(index as u32));
        } else if let Some(fresh) = replacements.remove(&group.raw) {
            sources.extend(std::iter::repeat_n(None, fresh.len()));
            groups.extend(fresh);
        }
    }
    for pair in &pairing.groups {
        if let Some(fresh) = replacements.remove(&pair.raw) {
            sources.extend(std::iter::repeat_n(None, fresh.len()));
            groups.extend(fresh);
        }
    }
    let mut seeds = old.seeds;
    seeds.retain(|row| !replaced.contains(row.name.as_str()));
    seeds.extend(
        fresh
            .seeds
            .into_iter()
            .filter(|row| replaced.contains(row.name.as_str())),
    );
    let belongs_to_replaced = |row: &FailureRow| {
        pairing.groups.iter().any(|pair| {
            replaced.contains(pair.raw.as_str())
                && (row.name == pair.raw || pair.jpegs.contains(&row.name))
        })
    };
    let mut failures = old.failures;
    failures.retain(|row| !belongs_to_replaced(row));
    merge_failure_rows(
        &mut failures,
        fresh
            .failures
            .into_iter()
            .filter(belongs_to_replaced)
            .collect(),
    );
    RetryPrepared {
        snapshot: RestoredPrepared {
            groups,
            seeds,
            failures,
        },
        sources,
        replaced: replaced.len(),
    }
}

async fn save_retry(
    store: StoredValue<ContributionDraftStore, LocalStorage>,
    old_count: u32,
    retry: &RetryPrepared,
    draft: &ContributionDraft,
) -> Result<(), String> {
    let sources = js_sys::Array::new();
    for (group, source) in retry.snapshot.groups.iter().zip(&retry.sources) {
        if let Some(index) = source {
            sources.push(&wasm_bindgen::JsValue::from(*index));
        } else {
            let images = prepared_images(std::iter::once(group)).await?;
            let bytes = postcard::to_allocvec(&DraftPreparedGroup {
                raw: group.raw.clone(),
                renders: group.renders.clone(),
                images,
                bytes_in: group.bytes_in,
                millis: group.millis,
                memory: group.memory,
            })
            .map_err(|error| error.to_string())?;
            sources.push(&js_sys::Uint8Array::from(bytes.as_slice()));
        }
    }
    let header = serde_json::to_string(&PreparedHeader {
        version: PREPARED_DRAFT_VERSION,
        group_count: sources.length(),
        seeds: retry.snapshot.seeds.clone(),
        failures: retry.snapshot.failures.clone(),
    })
    .map_err(|error| error.to_string())?;
    let settings = serde_json::to_string(draft).map_err(|error| error.to_string())?;
    let pending =
        store.with_value(|store| store.replace_prepared(old_count, &sources, &header, &settings));
    wasm_bindgen_futures::JsFuture::from(pending)
        .await
        .map_err(|error| format!("{error:?}"))?;
    Ok(())
}

/// Stream finished binary groups without constructing a second whole-drop
/// buffer. The old JSON form is accepted for drafts saved by earlier builds.
async fn read_prepared(
    store: StoredValue<ContributionDraftStore, LocalStorage>,
    routing: &BatchSet,
    approved: bool,
) -> Result<Option<RestoredPrepared>, String> {
    let pending = store.with_value(ContributionDraftStore::samples);
    let value = wasm_bindgen_futures::JsFuture::from(pending)
        .await
        .map_err(|error| format!("{error:?}"))?;
    if value.is_undefined() {
        return Ok(None);
    }
    let text = value
        .as_string()
        .ok_or("The saved preparation header is unreadable.")?;
    let Ok(header) = serde_json::from_str::<PreparedHeader>(&text) else {
        if !approved {
            return Ok(None);
        }
        return restore_legacy_prepared(&text, routing)
            .map(Some)
            .ok_or_else(|| "The saved preparation does not match its batches.".to_owned());
    };
    if header.version != PREPARED_DRAFT_VERSION && !(approved && header.version == 1) {
        return Err("The saved preparation uses an unsupported format.".to_owned());
    }
    let mut groups = Vec::new();
    for index in 0..header.group_count {
        let pending = store.with_value(|store| store.prepared_group(index));
        let value = wasm_bindgen_futures::JsFuture::from(pending)
            .await
            .map_err(|error| format!("{error:?}"))?;
        let bytes = value
            .dyn_into::<js_sys::Uint8Array>()
            .map_err(|_| "A saved preparation group is missing.".to_owned())?
            .to_vec();
        let group = if header.version == 1 {
            DraftPreparedGroup::from(
                postcard::from_bytes::<LegacyBinaryGroup>(&bytes)
                    .map_err(|error| error.to_string())?,
            )
        } else {
            postcard::from_bytes(&bytes).map_err(|error| error.to_string())?
        };
        groups.push(
            restore_prepared_group(group, routing)
                .ok_or("The saved preparation does not match its batches.")?,
        );
    }
    Ok(Some(RestoredPrepared {
        groups,
        seeds: header.seeds,
        failures: header.failures,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct MenuSetting {
    key: looklab_schema::ControlKey,
    step: i64,
}

fn parse_control_line(line: &str) -> Result<MenuSetting, String> {
    let (key, step) = line
        .split_once('=')
        .ok_or_else(|| format!("{line}: expected key=step"))?;
    let key =
        looklab_schema::ControlKey::new(key.trim()).map_err(|error| format!("{line}: {error}"))?;
    let step = step
        .trim()
        .parse::<i64>()
        .map_err(|_| format!("{line}: step is not an integer"))?;
    Ok(MenuSetting { key, step })
}

fn menu_settings(text: &str) -> Vec<MenuSetting> {
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            Some(MenuSetting {
                key: looklab_schema::ControlKey::new(key.trim()).ok()?,
                step: value.trim().parse().ok()?,
            })
        })
        .collect()
}

fn control_step(text: &str, key: &looklab_schema::ControlKey) -> Option<i64> {
    menu_settings(text)
        .into_iter()
        .find(|setting| setting.key == *key)
        .map(|setting| setting.step)
}

fn set_control_step(
    batches: RwSignal<BatchSet>,
    id: BatchId,
    key: &looklab_schema::ControlKey,
    step: i64,
) {
    batches.update(|set| {
        set.update(id, |group| {
            let mut fields = menu_settings(&group.fields.controls);
            match fields.iter_mut().find(|field| field.key == *key) {
                Some(field) => field.step = step,
                None => fields.push(MenuSetting {
                    key: key.clone(),
                    step,
                }),
            }
            group.fields.controls = fields
                .into_iter()
                .map(|field| format!("{}={}", field.key, field.step))
                .collect::<Vec<_>>()
                .join("\n");
        });
    });
}

fn clear_control(batches: RwSignal<BatchSet>, id: BatchId, key: &looklab_schema::ControlKey) {
    batches.update(|set| {
        set.update(id, |group| {
            group.fields.controls = menu_settings(&group.fields.controls)
                .into_iter()
                .filter(|field| field.key != *key)
                .map(|field| format!("{}={}", field.key, field.step))
                .collect::<Vec<_>>()
                .join("\n");
        });
    });
}

/// An empty number field clears an unreadable setting; a setting read from the
/// files keeps its saved value.
fn empty_numeric_control(
    batches: RwSignal<BatchSet>,
    id: BatchId,
    key: &looklab_schema::ControlKey,
    allow_empty: bool,
) {
    if allow_empty {
        clear_control(batches, id, key);
    } else if let Some(step) = batches.with_untracked(|set| {
        set.get(id)
            .and_then(|group| control_step(&group.fields.controls, key))
    }) {
        set_control_step(batches, id, key, step);
    }
}

/// A decimal for a number input; fractions that do not terminate are rounded.
fn rational_text(value: looklab_schema::Rational) -> String {
    if value.den == 1 {
        return value.num.to_string();
    }
    let mut text = format!("{:.6}", value.to_f64());
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text == "-0" { "0".to_owned() } else { text }
}

/// The value a number input shows for a step index.
fn control_value_text(control: &looklab_schema::Control, step: i64) -> String {
    control
        .value_at(step)
        .map_or_else(|| step.to_string(), rational_text)
}

/// The step index a number input's value names, rounded to the nearest step.
fn control_step_from_text(control: &looklab_schema::Control, text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    match control.kind {
        looklab_schema::ControlType::Int | looklab_schema::ControlType::Decimal => {
            let step = control.step?;
            if step.is_zero() {
                return None;
            }
            let value: f64 = text.parse().ok()?;
            let index = (value / step.to_f64()).round();
            if !index.is_finite() || index < i64::MIN as f64 || index > i64::MAX as f64 {
                return None;
            }
            Some(index as i64)
        }
        looklab_schema::ControlType::Enum | looklab_schema::ControlType::Bool => text.parse().ok(),
    }
}

/// The option values for a boolean control; only an unreadable setting gets an
/// empty state.
fn bool_choices(allow_empty: bool) -> Vec<(&'static str, &'static str)> {
    let mut choices = Vec::new();
    if allow_empty {
        choices.push(("", "Choose"));
    }
    choices.push(("0", "Off"));
    choices.push(("1", "On"));
    choices
}

/// One camera setting rendered by the schema's control type.
fn control_input(
    batches: RwSignal<BatchSet>,
    batch: BatchId,
    key: looklab_schema::ControlKey,
    control: Option<looklab_schema::Control>,
    field_id: Option<String>,
    label: String,
    allow_empty: bool,
) -> AnyView {
    let data_key = key.as_str().to_owned();
    let read_key = key.clone();
    let read = move || {
        batches.with(|set| {
            set.get(batch)
                .and_then(|group| control_step(&group.fields.controls, &read_key))
        })
    };
    let write_key = key.clone();
    let Some(control) = control else {
        return view! {
            <label class="menu-setting">{label}
                <input type="number" id=field_id data-key=data_key
                    prop:value=move || read().map(|step| step.to_string()).unwrap_or_default()
                    on:change=move |event| {
                        let text = event_target_value(&event);
                        if text.trim().is_empty() {
                            empty_numeric_control(batches, batch, &write_key, allow_empty);
                        } else if let Ok(step) = text.parse::<i64>() {
                            set_control_step(batches, batch, &write_key, step);
                        }
                    }/>
            </label>
        }
        .into_any();
    };
    match control.kind {
        looklab_schema::ControlType::Enum => {
            let options = control
                .values
                .iter()
                .flatten()
                .enumerate()
                .map(|(index, value)| {
                    view! {
                        <option value=index.to_string()>{enum_value_label(value.as_str())}</option>
                    }
                })
                .collect_view();
            let empty = allow_empty.then(|| view! { <option value="">"Choose"</option> });
            let read_key = key.clone();
            let write_key = key.clone();
            view! {
                <label class="menu-setting">{label}
                    <select id=field_id data-key=data_key
                        prop:value=move || {
                            batches.with(|set| {
                                set.get(batch).and_then(|group| {
                                    control_step(&group.fields.controls, &read_key)
                                })
                            }).map(|step| step.to_string()).unwrap_or_default()
                        }
                        on:change=move |event| {
                            let raw = event_target_value(&event);
                            if raw.is_empty() {
                                clear_control(batches, batch, &write_key);
                            } else if let Ok(step) = raw.parse::<i64>() {
                                set_control_step(batches, batch, &write_key, step);
                            }
                        }>
                        {empty}
                        {options}
                    </select>
                </label>
            }
            .into_any()
        }
        looklab_schema::ControlType::Bool => {
            let options = bool_choices(allow_empty)
                .into_iter()
                .map(|(value, label)| view! { <option value=value>{label}</option> })
                .collect_view();
            let read_key = key.clone();
            view! {
                <label class="menu-setting">{label}
                    <select id=field_id data-key=data_key
                        prop:value=move || {
                            batches.with(|set| {
                                set.get(batch).and_then(|group| {
                                    control_step(&group.fields.controls, &read_key)
                                })
                            }).map(|step| step.to_string()).unwrap_or_default()
                        }
                        on:change=move |event| {
                            let raw = event_target_value(&event);
                            if raw.is_empty() {
                                clear_control(batches, batch, &write_key);
                            } else if let Ok(step) = raw.parse::<i64>() {
                                set_control_step(batches, batch, &write_key, step);
                            }
                        }>
                        {options}
                    </select>
                </label>
            }
            .into_any()
        }
        looklab_schema::ControlType::Int | looklab_schema::ControlType::Decimal => {
            if control.range.is_none() || control.step.is_none() {
                return view! {
                    <label class="menu-setting">{label}
                        <input type="number" id=field_id data-key=data_key
                            prop:value=move || read().map(|step| step.to_string()).unwrap_or_default()
                            on:change=move |event| {
                                let text = event_target_value(&event);
                                if text.trim().is_empty() {
                                    empty_numeric_control(batches, batch, &write_key, allow_empty);
                                } else if let Ok(step) = text.parse::<i64>() {
                                    set_control_step(batches, batch, &write_key, step);
                                }
                            }/>
                    </label>
                }
                .into_any();
            }
            let min = control.range.as_ref().map(|range| rational_text(range.min));
            let max = control.range.as_ref().map(|range| rational_text(range.max));
            let step_attr = control.step.map(rational_text);
            let default_value = match control.default {
                looklab_schema::ControlDefault::Number(value) => rational_text(value),
                _ => String::new(),
            };
            let placeholder = default_value;
            let value_control = control.clone();
            let write_control = control;
            let read_key = key.clone();
            view! {
                <label class="menu-setting">{label}
                    <input type="number" id=field_id data-key=data_key min=min max=max step=step_attr
                        placeholder=placeholder
                        prop:value=move || {
                            batches.with(|set| {
                                set.get(batch).and_then(|group| {
                                    control_step(&group.fields.controls, &read_key)
                                })
                            }).map(|step| control_value_text(&value_control, step))
                                .unwrap_or_default()
                        }
                        on:change=move |event| {
                            let text = event_target_value(&event);
                            if text.trim().is_empty() {
                                empty_numeric_control(batches, batch, &write_key, allow_empty);
                            } else if let Some(step) =
                                control_step_from_text(&write_control, &text)
                            {
                                set_control_step(batches, batch, &write_key, step);
                            }
                        }/>
                </label>
            }
            .into_any()
        }
    }
}

#[wasm_bindgen::prelude::wasm_bindgen(inline_js = r#"
export async function contributePlatformStore() {
    return !!globalThis.PublicKeyCredential && await PublicKeyCredential.isUserVerifyingPlatformAuthenticatorAvailable();
}
export function contributeChoosePhotos(button, input) {
    button.closest("dialog").close();
    input.click();
}
"#)]
extern "C" {
    #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = contributePlatformStore)]
    async fn platform_store() -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue>;
    #[wasm_bindgen::prelude::wasm_bindgen(catch, js_name = contributeChoosePhotos)]
    fn choose_photos(
        button: &wasm_bindgen::JsValue,
        input: &wasm_bindgen::JsValue,
    ) -> Result<(), wasm_bindgen::JsValue>;
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProcessedGroup {
    pub(crate) raw: String,
    pub(crate) renders: Vec<RenderFile>,
    pub(crate) batch: BatchId,
    pub(crate) images: Vec<PrepSummary>,
    pub(crate) blobs: Vec<PreparedBlob>,
    pub(crate) bytes_in: u64,
    pub(crate) millis: f64,
    pub(crate) memory: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct SeedRow {
    pub(crate) name: String,
    pub(crate) seed: [u8; 32],
    /// Exact alignment and sampling order; historical drafts lack this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) accepted_jpegs: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum FailureKind {
    #[default]
    Other,
    EditorExport,
    Resaved,
    Alignment,
}

impl FailureKind {
    fn is_render_exclusion(self) -> bool {
        matches!(self, Self::EditorExport | Self::Resaved)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct FailureRow {
    pub(crate) name: String,
    pub(crate) message: String,
    #[serde(default)]
    pub(crate) kind: FailureKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Drop,
    Confirm,
    Processing,
    Inspector,
    Send,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SentSummary {
    pub(crate) renders: usize,
    pub(crate) deferred: usize,
    pub(crate) cameras: usize,
    pub(crate) priority: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HelpWay {
    ExistingPhotos,
    WantedShots,
    Rerender,
    PhonePattern,
    Gradient,
    ColorChart,
}

struct HelpGuide {
    title: &'static str,
    time: &'static str,
    impact: Impact,
    description: &'static str,
    steps: &'static [&'static str],
    action: &'static str,
}

impl HelpWay {
    const ALL: [Self; 6] = [
        Self::ExistingPhotos,
        Self::WantedShots,
        Self::Rerender,
        Self::PhonePattern,
        Self::Gradient,
        Self::ColorChart,
    ];

    fn guide(self) -> HelpGuide {
        match self {
            Self::ExistingPhotos => HelpGuide {
                title: "Share photos you already have",
                time: "About a minute",
                impact: Impact::Medium,
                description: "Start with RAW+JPEG pairs from your library.",
                steps: &[
                    "Find matching RAW and JPEG files straight from your camera, shot with a built-in look. Use the original JPEG, not an edited or exported copy.",
                    "Look in your memory card's DCIM folder or the folder where you keep camera originals. If you use a photo library, export the unmodified originals.",
                    "Choose both files in each pair, or add their folder. We pair them and read their camera settings on this device.",
                    "Check the groups, then review the color samples. Nothing is sent until you confirm the upload.",
                ],
                action: "Choose photos",
            },
            Self::WantedShots => HelpGuide {
                title: "Take a few wanted shots",
                time: "5 to 10 minutes",
                impact: Impact::High,
                description: "Fill a gap with colors we need to measure.",
                steps: &[
                    "Choose a request for your camera and the built-in look you will use.",
                    "Shoot RAW+JPEG at the lowest native ISO. Turn off lens corrections where possible and avoid motion.",
                    "Photograph the requested colors and lighting. Keep the original RAW+JPEG pairs to add below.",
                ],
                action: "I've got them, add photos",
            },
            Self::Rerender => HelpGuide {
                title: "Re-render a few RAWs in camera",
                time: "About 2 minutes",
                impact: Impact::High,
                description: "Try the same photos with other built-in looks.",
                steps: &[
                    "Choose 3 RAW photos with a mix of colors, shadows and highlights. Keep the original RAW and camera JPEG files.",
                    "Use your camera's playback menu to open RAW conversion. Select a built-in look and save a new JPEG.",
                    "Repeat with other built-in looks for the same 3 RAWs. Save each JPEG without overwriting the earlier versions.",
                    "Add each RAW, its original camera JPEG and all its re-rendered JPEGs together in one upload. This lets us link the versions as one capture. Separate uploads of the same RAW count as separate captures.",
                ],
                action: "Add the photos",
            },
            Self::PhonePattern => HelpGuide {
                title: "Photograph a pattern on your phone",
                time: "About 3 minutes",
                impact: Impact::Medium,
                description: "Add a wider range of saturated colors.",
                steps: &[
                    "Open the measurement pattern on your phone",
                    "Turn off Night Shift, True Tone and adaptive color on the phone.",
                    "Fill about 60% of the camera frame with the pattern and defocus slightly.",
                    "Shoot RAW+JPEG at your lowest native ISO, with lens corrections off where possible. Take 3 shots at 0, −1 and −2 EV exposure compensation.",
                ],
                action: "Add the pattern shots",
            },
            Self::Gradient => HelpGuide {
                title: "Photograph a gradient",
                time: "About 2 minutes",
                impact: Impact::Medium,
                description: "Help measure contrast and neutral tint.",
                steps: &[
                    "Find a smooth gradient from white to black, lit by a single light source.",
                    "Set white balance for that light. Shoot RAW+JPEG at the lowest native ISO, with lens corrections off where possible.",
                    "Defocus the gradient so the change from light to dark is smooth and covers the frame evenly.",
                    "Take one shot with the white end bright enough to clip in the RAW. Keep both the original RAW and JPEG.",
                ],
                action: "Add the gradient shot",
            },
            Self::ColorChart => HelpGuide {
                title: "Photograph a color chart",
                time: "About 5 minutes",
                impact: Impact::Low,
                description: "Chart shots count as ordinary photos for now.",
                steps: &[
                    "Use a ColorChecker Classic 24, SG 140 or Passport chart.",
                    "Light the chart evenly without glare. Keep it still and fill 30 to 60% of the frame.",
                    "Shoot RAW+JPEG Fine at the lowest native ISO. Turn off lens corrections where possible.",
                    "Use one built-in look for all 3 shots, such as Provia / Standard on Fujifilm, and set white balance to the light.",
                    "Take 3 shots total: 0, −1 and −2 EV exposure compensation. Keep all 3 original RAW+JPEG pairs. You do not need to repeat the bracket for each look.",
                    "Want to contribute more? Re-render just the 0 EV RAW in camera using other built-in looks, keeping the other settings unchanged. Add those JPEGs with the original RAW+JPEG pairs in one upload. No re-renders of the −1 and −2 EV RAWs are needed.",
                    "For now, chart shots count as ordinary photos; chart analysis is not available yet.",
                ],
                action: "Add the chart shots",
            },
        }
    }
}

#[component]
fn HelpWalkthrough(
    way: HelpWay,
    open: RwSignal<bool>,
    on_choose: Callback<leptos::ev::MouseEvent>,
) -> impl IntoView {
    let guide = way.guide();
    view! {
        <Dialog title=guide.title.to_owned() open>
            <div class="help-walkthrough">
                <p class="help-meta">{guide.time} " · " {guide.impact.label()}</p>
                <ol class="help-steps">
                    {guide.steps.iter().enumerate().map(|(index, step)| {
                        if way == HelpWay::PhonePattern && index == 0 {
                            view! { <li><PhonePatternLink label=*step/></li> }.into_any()
                        } else {
                            view! { <li>{*step}</li> }.into_any()
                        }
                    }).collect_view()}
                </ol>
                {(way == HelpWay::WantedShots).then(|| view! {
                    <WantedCards limit=3 show_actions=false/>
                    <p>
                        <a href=crate::base::site_url("/contribute/wanted")>
                            "See all wanted shots"
                        </a>
                    </p>
                })}
                <button class="button-primary" on:click=move |event| on_choose.run(event)>
                    {guide.action}
                </button>
            </div>
        </Dialog>
    }
}

#[component]
fn PhonePatternLink(label: &'static str) -> impl IntoView {
    let path = crate::base::site_url(&format!(
        "/pattern/{}",
        super::pattern::fixture_seed().to_hex()
    ));
    let absolute = web_sys::window()
        .and_then(|window| window.location().href().ok())
        .and_then(|base| web_sys::Url::new_with_base(&path, &base).ok());
    view! {
        <a href=path target="_blank" rel="noopener noreferrer">{label}</a>
        <p>"Tap the pattern to hide browser toolbars where supported. Set the screen brightness to maximum."</p>
        {match absolute {
            Some(url) => {
                let address = url.href();
                let qr = qrcodegen::QrCode::encode_text(
                    &address,
                    qrcodegen::QrCodeEcc::Medium,
                );
                view! {
                    <div class="phone-pattern-target">
                        <figure>
                            {match qr {
                                Ok(code) => pattern_qr(code).into_any(),
                                Err(_) => view! {
                                    <p role="alert">"This address is too long for a QR code. Open or copy the link instead."</p>
                                }.into_any(),
                            }}
                            <figcaption>"Scan with your phone"</figcaption>
                        </figure>
                        <label>
                            "Or copy this link"
                            <input type="text" readonly aria-label="Pattern URL" prop:value=address/>
                        </label>
                    </div>
                }.into_any()
            },
            None => view! {
                <p role="alert">"The phone link is unavailable in this browser."</p>
            }.into_any(),
        }}
    }
}

fn pattern_qr(code: qrcodegen::QrCode) -> impl IntoView {
    let side = code.size();
    let extent = side + 8;
    let mut modules = String::with_capacity((side * side * 10) as usize);
    for y in 0..side {
        let mut x = 0;
        while x < side {
            if !code.get_module(x, y) {
                x += 1;
                continue;
            }
            let start = x;
            while x < side && code.get_module(x, y) {
                x += 1;
            }
            let length = x - start;
            let _ = write!(modules, "M{} {}h{length}v1h-{length}z", start + 4, y + 4);
        }
    }
    view! {
        <svg
            class="pattern-qr"
            xmlns="http://www.w3.org/2000/svg"
            viewBox=format!("0 0 {extent} {extent}")
            role="img"
            aria-label="Scan to open the measurement pattern"
            shape-rendering="crispEdges"
        >
            <rect width=extent height=extent fill="#ffffff"/>
            <path d=modules fill="#000000"/>
        </svg>
    }
}

#[component]
pub fn ContributePage() -> impl IntoView {
    let session_context = crate::session::use_session();
    let stage = RwSignal::new(Stage::Drop);
    let current = RwSignal::new(StepIndex(0));
    let furthest = RwSignal::new(StepIndex(0));
    let file_picker = NodeRef::<leptos::html::Input>::new();
    let selected_help = RwSignal::new(HelpWay::ExistingPhotos);
    let help_open = RwSignal::new(false);
    Effect::new(move |_| {
        stage.set(match current.get().0 {
            0 => Stage::Drop,
            1 => Stage::Confirm,
            2 => Stage::Processing,
            3 => Stage::Inspector,
            4 => Stage::Send,
            _ => Stage::Done,
        });
    });
    let plan = RwSignal::new(None::<PairingPlan>);
    let all_files = RwSignal::new_local(Vec::<LocalFile>::new());
    let parsed_metadata = StoredValue::new_local(Vec::<(String, ParsedMetadata)>::new());
    let batches = RwSignal::new(BatchSet::default());
    let catalog = RwSignal::new(None::<GroupCatalog>);
    let catalog_attempted = RwSignal::new(false);
    let catalog_generation = RwSignal::new(0_u64);
    let required_missing = Signal::derive(move || {
        let catalog = catalog.get();
        let attempted = catalog_attempted.get();
        batches.with(|set| missing_required_values(set, catalog.as_ref(), attempted))
    });
    let required_blocked = Signal::derive(move || !required_missing.get().is_empty());
    let prepared_required_blocked = Signal::derive(move || {
        let catalog = catalog.get();
        let attempted = catalog_attempted.get();
        batches.with(|set| {
            !missing_required_values_for_prepared(set, catalog.as_ref(), attempted).is_empty()
        })
    });
    let focus_field = RwSignal::new(None::<(BatchId, String)>);
    let batch_epoch = RwSignal::new(0_u64);
    let manuals = RwSignal::new(BTreeMap::<String, looklab_publish::ManualPage>::new());
    let manual_envelopes = RwSignal::new(BTreeMap::<String, ManualConfirmationEnvelope>::new());
    let manual_error = RwSignal::new(None::<String>);
    let confirmation_notice = RwSignal::new(None::<String>);
    let requested_manuals = StoredValue::new_local(BTreeSet::<String>::new());
    Effect::new(move |_| {
        let _ = batch_epoch.get();
        let active = batches.with(active_bodies);
        manual_envelopes.update(|envelopes| envelopes.retain(|id, _| active.contains(id)));
        for id in active {
            if manuals.with(|manuals| manuals.contains_key(&id))
                || requested_manuals.with_value(|requested| requested.contains(&id))
            {
                continue;
            }
            let Ok(body) = looklab_schema::BodyId::new(&id) else {
                continue;
            };
            requested_manuals.update_value(|requested| {
                requested.insert(id.clone());
            });
            let make = body.make().to_owned();
            let model = body.model().to_owned();
            spawn_local(async move {
                match data::manual(&make, &model).await {
                    Ok(Some(page)) => {
                        manuals.update(|manuals| {
                            manuals.insert(id, page);
                        });
                    }
                    Ok(None) => {}
                    Err(error) => manual_error.set(Some(error)),
                }
            });
        }
    });
    let selected_batch = RwSignal::new(None::<BatchId>);
    Effect::new(move |_| {
        let Some((batch, key)) = focus_field.get() else {
            return;
        };
        if selected_batch.get() != Some(batch) {
            return;
        }
        focus_field.set(None);
        let id = unmapped_field_id(batch, &key);
        let _ = set_timeout_with_handle(
            move || {
                if let Some(element) = document().get_element_by_id(&id)
                    && let Ok(element) = element.dyn_into::<web_sys::HtmlElement>()
                {
                    let _ = element.focus();
                }
            },
            std::time::Duration::ZERO,
        );
    });
    let snapshot_version = RwSignal::new(0_u64);
    let prefill_ledger = StoredValue::new_local(PrefillLedger::default());
    let worker_count = RwSignal::new(default_worker_count());
    let processed = RwSignal::new_local(Vec::<ProcessedGroup>::new());
    let prepared_saved = RwSignal::new(false);
    let preparation_ready =
        move || furthest.get().0 >= 3 && processed.with(|groups| !groups.is_empty());
    let journal = RwSignal::new(None::<SendJournal>);
    let frozen = Signal::derive(move || journal.with(Option::is_some));
    let pause_requested = RwSignal::new(false);
    let discarded = RwSignal::new(false);
    let seeds = RwSignal::new(Vec::<SeedRow>::new());
    let coverage = RwSignal::new(None::<CoverageMap>);
    let points = RwSignal::new(Vec::<[f32; 3]>::new());
    let preparation_progress = RwSignal::new((0_usize, 0_usize));
    let preparation_detail = RwSignal::new(String::new());
    let failures = RwSignal::new(Vec::<FailureRow>::new());
    let journal_error = RwSignal::new(false);
    let sent_summary = RwSignal::new(None::<SentSummary>);
    let busy = RwSignal::new(false);
    let enumerating = RwSignal::new(None::<usize>);
    let intake_progress = RwSignal::new(Some("Restoring local draft…".to_owned()));
    let intake_target = RwSignal::new(None::<StepIndex>);
    let draft_reread = RwSignal::new(false);
    let scan_progress = move |done, total| {
        intake_progress.set(Some(format!(
            "Reading photo metadata… {done} of {total} files"
        )));
    };
    let reload_required = RwSignal::new(false);
    let message = RwSignal::new(None::<String>);
    let camera_check_generation = RwSignal::new(0_u64);
    let revalidate_camera = Callback::new(move |(id, body): (BatchId, String)| {
        let generation = camera_check_generation.get_untracked() + 1;
        camera_check_generation.set(generation);
        let requested = body.clone();
        prepared_saved.set(false);
        processed.set(Vec::new());
        seeds.set(Vec::new());
        failures
            .set(plan.with(|plan| plan.as_ref().map(render_exclusion_rows).unwrap_or_default()));
        coverage.set(None);
        points.set(Vec::new());
        furthest.set(StepIndex(1));
        current.set(StepIndex(1));
        busy.set(true);
        message.set(Some("Checking the camera and its settings.".to_owned()));
        let (raws, renders) = batches.with(|set| {
            set.get(id)
                .map(|group| (group.raws.clone(), group.renders.clone()))
                .unwrap_or_default()
        });
        let names = raws
            .iter()
            .cloned()
            .chain(renders.iter().map(|render| render.as_str().to_owned()))
            .collect::<Vec<_>>();
        spawn_local(async move {
            let site = match looklab_schema::BodyId::new(&body) {
                Ok(camera) => site_body(camera.make(), camera.model()).await,
                Err(error) => Err(SiteBodyError::Unavailable(format!(
                    "Enter the camera as make/model: {error}"
                ))),
            };
            if camera_check_generation.get_untracked() != generation {
                return;
            }
            let still_current = batches.with_untracked(|set| {
                set.get(id)
                    .is_some_and(|group| group.fields.body == requested)
            });
            if !still_current {
                busy.set(false);
                return;
            }
            let site = match site {
                Ok(site) => site,
                Err(error) => {
                    let reason = error.message().to_owned();
                    let blocks = error.blocks();
                    batches.update(|set| {
                        set.update(id, |group| {
                            group.camera_ready = false;
                            group.blocked = blocks.then(|| reason.clone());
                        });
                    });
                    message.set(Some(reason));
                    busy.set(false);
                    return;
                }
            };
            let schema = site.schema.clone();
            if let Ok(index) = data::index().await {
                catalog.update(|catalog| match catalog {
                    Some(catalog) => catalog.put_schema(schema),
                    None => {
                        *catalog = Some(GroupCatalog {
                            index,
                            schemas: vec![schema],
                        })
                    }
                });
            }
            if site.schema.needs_mapping() {
                batches.update(|set| {
                    set.update(id, |group| {
                        group.fields.body.clone_from(&site.body);
                        group.fields.sim.clear();
                        group.fields.controls.clear();
                        group.reproduced.clear();
                        group.unmapped.clear();
                        group.unavailable.clear();
                        group.family = None;
                        group.mono_filter = None;
                        group.camera_ready = true;
                        group.blocked = None;
                    });
                });
                message.set(Some(WAITING_MAPPING.to_owned()));
                busy.set(false);
                return;
            }
            let prefill = parsed_metadata.with_value(|parsed| {
                let pair_files = parsed
                    .iter()
                    .filter(|(name, _)| names.iter().any(|wanted| wanted == name))
                    .map(|(name, metadata)| (name.as_str(), metadata))
                    .collect::<Vec<_>>();
                prefill_settings_parsed(&site.yaml, &pair_files)
            });
            match prefill {
                Ok(prefill) => {
                    batches.update(|set| {
                        set.update(id, |group| {
                            apply_site_prefill(group, &site.body, prefill.clone())
                        });
                    });
                    message.set(Some(
                        "Camera settings loaded. Process these photos again before sending."
                            .to_owned(),
                    ));
                }
                Err(error) => {
                    batches.update(|set| {
                        set.update(id, |group| {
                            group.fields.body = site.body.clone();
                            group.camera_ready = true;
                            group.blocked = None;
                            group.fields.sim.clear();
                            group.fields.controls.clear();
                            group.reproduced.clear();
                            group.unmapped.clear();
                            group.unavailable.clear();
                            group.family = None;
                            group.mono_filter = None;
                            group.monochrome.clear();
                        });
                    });
                    message.set(Some(format!(
                        "Camera found, but these files do not give its settings: {error}"
                    )));
                }
            }
            busy.set(false);
        });
    });
    let invalidate_preparation = Callback::new(move |()| {
        let had_preparation = processed.with_untracked(|groups| !groups.is_empty());
        prepared_saved.set(false);
        processed.set(Vec::new());
        seeds.set(Vec::new());
        failures.update(|rows| {
            rows.retain(|row| row.kind.is_render_exclusion());
            merge_failure_rows(
                rows,
                plan.with(|plan| plan.as_ref().map(render_exclusion_rows).unwrap_or_default()),
            );
        });
        coverage.set(None);
        points.set(Vec::new());
        furthest.set(StepIndex(1));
        current.set(StepIndex(1));
        message.set(had_preparation.then(|| {
            "Your selection changed. Prepare the selected photos again before sending.".to_owned()
        }));
    });
    let on_help_choose = Callback::new(move |event: leptos::ev::MouseEvent| {
        help_open.set(false);
        if busy.get_untracked() || enumerating.get_untracked().is_some() {
            return;
        }
        current.set(StepIndex(0));
        if let (Some(button), Some(input)) = (event.current_target(), file_picker.get())
            && choose_photos(button.as_ref(), input.as_ref()).is_err()
        {
            message.set(Some(
                "Choose files in the drop area to continue.".to_owned(),
            ));
        }
    });
    let available = crate::base::server_available();
    let no_platform_store = RwSignal::new(false);
    let draft_loaded = RwSignal::new(false);
    let draft_complete = RwSignal::new(false);
    let draft_unavailable = RwSignal::new(false);
    let consent_guard_warning = RwSignal::new(None::<&'static str>);
    let draft_files = RwSignal::new(Vec::<DraftFile>::new());
    let draft_store = StoredValue::new_local(ContributionDraftStore::new());
    let guard_consent = move || draft_store.with_value(ContributionDraftStore::guard_consent);
    let replace_batches = move |readings: Vec<PairReading>| {
        let rows = exclusion_rows(&readings);
        let set = BatchSet::from_readings(&readings);
        let first = set.groups().first().map(|group| group.id);
        camera_check_generation.update(|generation| *generation += 1);
        batches.set(set);
        failures.set(rows);
        selected_batch.set(first);
        batch_epoch.update(|epoch| *epoch += 1);
    };
    on_cleanup(move || {
        let _ = draft_store.with_value(ContributionDraftStore::release);
    });
    Effect::new(move |_| {
        let Some(mut target) = intake_target.get() else {
            return;
        };
        if !catalog_attempted.get() {
            return;
        }
        if !draft_loaded.get_untracked() {
            if draft_reread.get_untracked() {
                target = StepIndex(1);
                message.set(Some("Camera settings were read again from your saved originals because the settings snapshot or preparation format changed. Check the groups and prepare again; previous editable declarations were not carried over.".to_owned()));
            } else if required_blocked.get_untracked() {
                target = StepIndex(1);
                message.set(Some(
                    "Your local draft is ready to resume. Enter the missing camera settings before processing."
                        .to_owned(),
                ));
            } else {
                message.set(Some(
                    "Your local draft is ready to resume. Nothing has been sent.".to_owned(),
                ));
            }
        }
        intake_target.set(None);
        furthest.set(target);
        current.set(target);
        intake_progress.set(None);
        draft_loaded.set(true);
        busy.set(false);
    });
    Effect::new(move |_| {
        if draft_complete.get() || frozen.get() || busy.get() || !required_blocked.get() {
            return;
        }
        if current.get().0 > 1 {
            current.set(StepIndex(1));
            furthest.set(StepIndex(1));
            message.set(Some(
                "A camera setting needs a valid value. Check the groups before continuing."
                    .to_owned(),
            ));
        }
    });
    spawn_local(async move {
        let claim = wasm_bindgen_futures::JsFuture::from(
            draft_store.with_value(ContributionDraftStore::claim),
        )
        .await;
        if claim.as_ref().ok().and_then(wasm_bindgen::JsValue::as_bool) != Some(true) {
            intake_progress.set(None);
            message.set(Some(match claim {
                Ok(_) => "A contribution is open in another tab. Close that tab and reload here.".to_owned(),
                Err(_) => "This browser cannot safely save contribution progress. Allow local storage and reload.".to_owned(),
            }));
            return;
        }
        let saved_journal = wasm_bindgen_futures::JsFuture::from(
            draft_store.with_value(ContributionDraftStore::journal),
        )
        .await;
        let saved_journal = match saved_journal {
            Ok(value) if value.is_undefined() => None,
            Ok(value) => match value
                .as_string()
                .and_then(|text| serde_json::from_str::<SendJournal>(&text).ok())
            {
                Some(journal) => Some(journal),
                None => {
                    intake_progress.set(None);
                    message.set(Some("The saved send could not be read. Nothing was resent. You can discard the unsent draft or reload to try again.".to_owned()));
                    journal_error.set(true);
                    return;
                }
            },
            Err(_) => {
                intake_progress.set(None);
                message.set(Some(
                    "Could not check for an unfinished send. Reload to try again.".to_owned(),
                ));
                return;
            }
        };
        let status = draft_store.with_value(ContributionDraftStore::guard_status);
        let guard = ConsentGuard::of(&status);
        let deny_monochrome = matches!(guard, ConsentGuard::Pending | ConsentGuard::Unavailable);
        let _ = idb::remove(idb::StorageKey::DRAFT).await;
        let stored = wasm_bindgen_futures::JsFuture::from(
            draft_store.with_value(ContributionDraftStore::settings),
        )
        .await;
        if let Ok(value) = stored
            && let Some(text) = value.as_string()
            && let Ok(draft) = serde_json::from_str::<ContributionDraft>(&text)
        {
            if let Some(approved) = saved_journal.as_ref() {
                intake_progress.set(Some(
                    "Restoring approved samples and send progress…".to_owned(),
                ));
                journal.set(Some(approved.clone()));
                let routing = BatchSet::from_groups(draft.batches);
                let serial_raws = routing
                    .groups()
                    .iter()
                    .filter(|group| approved.needs_serial(group.id))
                    .flat_map(|group| group.raws.iter().cloned())
                    .collect::<BTreeSet<_>>();
                let mut originals = Vec::new();
                for file in draft
                    .files
                    .iter()
                    .filter(|file| serial_raws.contains(&file.name))
                {
                    let pending = draft_store.with_value(|store| store.stored_file(file));
                    if let Ok(file) = read_draft_file(pending, file).await {
                        originals.push(file);
                    }
                }
                if let Ok(scanned) = scan_metadata(&originals, scan_progress).await {
                    parsed_metadata.set_value(
                        scanned
                            .into_iter()
                            .filter_map(|file| file.into_parsed())
                            .collect(),
                    );
                }
                let prepared = read_prepared(draft_store, &routing, true).await;
                if let Ok(Some(prepared)) = prepared {
                    let (map, display_points) = inspect_processed(&prepared.groups).await;
                    if map.is_some() && !prepared.groups.is_empty() {
                        prepared_saved.set(true);
                        coverage.set(map);
                        points.set(display_points);
                        processed.set(prepared.groups);
                        seeds.set(prepared.seeds);
                    }
                    failures.set(prepared.failures);
                }
                batches.set(routing);
                draft_files.set(draft.files);
                furthest.set(StepIndex(4));
                current.set(StepIndex(4));
                intake_progress.set(None);
                draft_loaded.set(true);
                message.set(Some(if prepared_saved.get_untracked() {
                    "Your approved contribution is ready to resume. We'll check what was received before sending anything else.".to_owned()
                } else {
                    "Some approved samples could not be restored. We can still check what was received, but missing samples cannot be resent. Reload to try again.".to_owned()
                }));
                return;
            }
            let mut files = Vec::with_capacity(draft.files.len());
            for file in &draft.files {
                let pending = draft_store.with_value(|store| store.stored_file(file));
                match read_draft_file(pending, file).await {
                    Ok(file) => files.push(file),
                    Err(error) => {
                        intake_progress.set(None);
                        message.set(Some(error));
                        draft_loaded.set(true);
                        return;
                    }
                }
            }
            let scanned = match scan_metadata(&files, scan_progress).await {
                Ok(scanned) => scanned,
                Err(error) => {
                    intake_progress.set(None);
                    message.set(Some(error));
                    draft_loaded.set(true);
                    return;
                }
            };
            intake_progress.set(Some("Grouping photos…".to_owned()));
            let _ = wasm_bindgen_futures::JsFuture::from(crate::ui::yield_browser()).await;
            let pairing = inspect_metadata(&scanned);
            let parsed = scanned
                .into_iter()
                .filter_map(|file| file.into_parsed())
                .collect::<Vec<(String, ParsedMetadata)>>();
            if let Ok(pairing) = pairing
                && !pairing.groups.is_empty()
            {
                let current_snapshot = data::index()
                    .await
                    .ok()
                    .map(|index| index.community_snapshot_version);
                let needs_reread = draft.version != PREPARED_DRAFT_VERSION
                    || current_snapshot.is_none()
                    || draft.snapshot_version != current_snapshot;
                draft_reread.set(needs_reread);
                if let Some(version) = current_snapshot {
                    snapshot_version.set(version);
                }
                let (mut set, render_exclusions) = if needs_reread
                    || draft.batches.is_empty()
                    || draft.batches.iter().any(|group| group.renders.is_empty())
                {
                    intake_progress.set(Some("Reading camera settings…".to_owned()));
                    let _ = wasm_bindgen_futures::JsFuture::from(crate::ui::yield_browser()).await;
                    let Some(epoch) = prefill_ledger.try_update_value(PrefillLedger::reset) else {
                        intake_progress.set(None);
                        draft_loaded.set(true);
                        return;
                    };
                    let readings =
                        read_pairs(&pairing, &files, &parsed, prefill_ledger, epoch).await;
                    (
                        BatchSet::from_readings(&readings),
                        exclusion_rows(&readings),
                    )
                } else {
                    (BatchSet::from_groups(draft.batches), Vec::new())
                };
                if deny_monochrome {
                    set.set_monochrome_consent(false);
                }
                let drop_prepared = deny_monochrome && set.monochrome_tally().total > 0;
                if matches!(guard, ConsentGuard::Unavailable) && drop_prepared {
                    consent_guard_warning.set(Some(
                        "This browser can't check your saved B&W choice, so B&W renders are left out. Select them again to include them.",
                    ));
                }
                let routing = set.clone();
                let first = set.groups().first().map(|group| group.id);
                camera_check_generation.update(|generation| *generation += 1);
                batches.set(set);
                selected_batch.set(first);
                batch_epoch.update(|epoch| *epoch += 1);
                all_files.set(files);
                parsed_metadata.set_value(parsed);
                draft_files.set(draft.files);
                let plan_exclusions = render_exclusion_rows(&pairing);
                catalog_generation.update(|generation| *generation += 1);
                catalog_attempted.set(false);
                plan.set(Some(pairing));
                intake_progress.set(Some("Restoring saved settings and samples…".to_owned()));
                let _ = wasm_bindgen_futures::JsFuture::from(crate::ui::yield_browser()).await;
                let prepared = if drop_prepared || needs_reread {
                    None
                } else {
                    read_prepared(draft_store, &routing, false)
                        .await
                        .ok()
                        .flatten()
                };
                let RestoredPrepared {
                    groups,
                    seeds: restored_seeds,
                    failures: restored_failures,
                } = prepared.unwrap_or(RestoredPrepared {
                    groups: Vec::new(),
                    seeds: Vec::new(),
                    failures: Vec::new(),
                });
                let mut restored_failures = restored_failures;
                merge_failure_rows(&mut restored_failures, render_exclusions);
                merge_failure_rows(&mut restored_failures, plan_exclusions);
                if !groups.is_empty() {
                    let (map, display_points) = inspect_processed(&groups).await;
                    if map.is_some() {
                        prepared_saved.set(true);
                        coverage.set(map);
                        points.set(display_points);
                        processed.set(groups);
                        seeds.set(restored_seeds);
                    }
                }
                failures.set(restored_failures);
                intake_progress.set(Some("Reading camera settings…".to_owned()));
                intake_target.set(Some(if processed.with(Vec::is_empty) {
                    StepIndex(1)
                } else {
                    StepIndex(3)
                }));
                return;
            }
        }
        if saved_journal.is_some() {
            journal_error.set(true);
            message.set(Some("The approved draft could not be restored. Nothing else was sent. Discard the unsent draft or reload to try again.".to_owned()));
            intake_progress.set(None);
            return;
        }
        intake_progress.set(None);
        draft_loaded.set(true);
    });
    Effect::new(move |_| {
        if !draft_loaded.get() {
            return;
        }
        if draft_complete.get() || frozen.get() {
            return;
        }
        if busy.get() {
            return;
        }
        let draft = ContributionDraft {
            files: draft_files.get(),
            batches: batches.with(|set| set.groups().to_vec()),
            version: PREPARED_DRAFT_VERSION,
            snapshot_version: Some(snapshot_version.get()),
        };
        let retain_prepared = prepared_saved.get();
        if let Ok(text) = serde_json::to_string(&draft) {
            draft_store.with_value(|store| store.schedule(&text, retain_prepared));
        }
    });
    spawn_local(async move {
        no_platform_store.set(
            platform_store()
                .await
                .ok()
                .and_then(|value| value.as_bool())
                == Some(false),
        );
    });
    Effect::new(move |_| {
        batch_epoch.get();
        let Some(facts) = plan.with(|plan| plan.as_ref().map(|plan| plan.facts.clone())) else {
            return;
        };
        let generation = catalog_generation.get_untracked() + 1;
        catalog_generation.set(generation);
        catalog_attempted.set(false);
        spawn_local(async move {
            if let Ok(index) = data::index().await {
                if catalog_generation.get_untracked() != generation {
                    return;
                }
                snapshot_version.set(index.community_snapshot_version);
                let bodies = batches.with_untracked(|set| bodies_to_load(&facts, &index, set));
                let mut schemas = Vec::new();
                for body in bodies {
                    if let Ok(site) = site_body_from_index(&index, body.make(), body.model()).await
                    {
                        let schema = site.schema;
                        schemas.push(schema);
                    }
                }
                if catalog_generation.get_untracked() != generation {
                    return;
                }
                catalog.update(|catalog| match catalog {
                    Some(catalog) => {
                        for schema in schemas {
                            catalog.put_schema(schema);
                        }
                    }
                    None => *catalog = Some(GroupCatalog { index, schemas }),
                });
            }
            if catalog_generation.get_untracked() == generation {
                catalog_attempted.set(true);
            }
        });
    });

    let on_files = Callback::new(move |selected: Vec<web_sys::File>| {
        if selected.is_empty() || busy.get_untracked() || !draft_loaded.get_untracked() {
            return;
        }
        message.set(None);
        intake_progress.set(Some(format!(
            "Reading photo metadata… 0 of {} files",
            selected.len()
        )));
        busy.set(true);
        spawn_local(async move {
            let files = selected_files(selected);
            let scanned = match scan_metadata(&files, scan_progress).await {
                Ok(scanned) => scanned,
                Err(error) => {
                    message.set(Some(error));
                    intake_progress.set(None);
                    busy.set(false);
                    return;
                }
            };
            intake_progress.set(Some("Grouping photos…".to_owned()));
            let _ = wasm_bindgen_futures::JsFuture::from(crate::ui::yield_browser()).await;
            let pairing = inspect_metadata(&scanned);
            let parsed = scanned
                .into_iter()
                .filter_map(|file| file.into_parsed())
                .collect::<Vec<(String, ParsedMetadata)>>();
            match pairing {
                Ok(pairing) => {
                    prepared_saved.set(false);
                    processed.set(Vec::new());
                    seeds.set(Vec::new());
                    failures.set(Vec::new());
                    coverage.set(None);
                    points.set(Vec::new());
                    draft_complete.set(false);
                    intake_progress.set(Some("Saving files on this device…".to_owned()));
                    let _ = wasm_bindgen_futures::JsFuture::from(crate::ui::yield_browser()).await;
                    match draft_file_entries(&files) {
                        Ok((references, entries)) => {
                            let pending = draft_store
                                .with_value(|store| store.replace_files(entries.as_ref()));
                            if wasm_bindgen_futures::JsFuture::from(pending).await.is_ok() {
                                draft_unavailable.set(false);
                                draft_files.set(references);
                            } else {
                                draft_unavailable.set(true);
                                draft_files.set(Vec::new());
                            }
                        }
                        Err(error) => {
                            draft_unavailable.set(true);
                            draft_files.set(Vec::new());
                            message.set(Some(error));
                        }
                    }
                    intake_progress.set(Some("Reading camera settings…".to_owned()));
                    let _ = wasm_bindgen_futures::JsFuture::from(crate::ui::yield_browser()).await;
                    let Some(epoch) = prefill_ledger.try_update_value(PrefillLedger::reset) else {
                        intake_progress.set(None);
                        busy.set(false);
                        return;
                    };
                    let readings =
                        read_pairs(&pairing, &files, &parsed, prefill_ledger, epoch).await;
                    all_files.set(files);
                    parsed_metadata.set_value(parsed);
                    if prefill_ledger.with_value(|ledger| ledger.is_current(epoch)) {
                        replace_batches(readings);
                        catalog_generation.update(|generation| *generation += 1);
                        catalog_attempted.set(false);
                        plan.set(Some(pairing));
                        intake_target.set(Some(StepIndex(1)));
                        return;
                    }
                }
                Err(error) => message.set(Some(error.to_string())),
            }
            intake_progress.set(None);
            busy.set(false);
        });
    });

    let process = move |_| {
        let Some(pairing) = plan.get() else {
            return;
        };
        let mut excluded_rows = failures
            .get_untracked()
            .into_iter()
            .filter(|row| row.kind.is_render_exclusion())
            .collect::<Vec<_>>();
        let batches = batches.get_untracked();
        if batches.sendable_count() == 0 {
            message.set(Some("No batches are selected for photo preparation. Restore or select eligible batches first.".to_owned()));
            return;
        }
        merge_failure_rows(&mut excluded_rows, batches.unresolved_rows());
        let pairing = without_excluded_renders(&pairing, &excluded_rows);
        let files = all_files.get();
        let count = worker_count.get().max(1);
        if !missing_required_values(
            &batches,
            catalog.get_untracked().as_ref(),
            catalog_attempted.get_untracked(),
        )
        .is_empty()
        {
            message.set(Some(
                "Resolve the highlighted camera settings or leave out the affected batches before processing."
                    .to_owned(),
            ));
            current.set(StepIndex(1));
            return;
        }
        if let Err(error) = validate_batch_sims(&batches, catalog.get_untracked().as_ref()) {
            message.set(Some(error));
            current.set(StepIndex(1));
            return;
        }
        busy.set(true);
        prepared_saved.set(false);
        processed.set(Vec::new());
        coverage.set(Some(CoverageMap::empty()));
        points.set(Vec::new());
        preparation_progress.set((0, pairing.groups.len()));
        preparation_detail.set(String::new());
        furthest.set(StepIndex(2));
        current.set(StepIndex(2));
        message.set(Some(
            "Processing locally. Nothing leaves this page yet.".to_owned(),
        ));
        spawn_local(async move {
            // Remove an earlier finished header before generating replacement samples.
            let pending = draft_store.with_value(ContributionDraftStore::begin_prepared);
            if wasm_bindgen_futures::JsFuture::from(pending).await.is_err() {
                if busy.try_get_untracked().is_none() {
                    return;
                }
                draft_unavailable.set(true);
            }
            let progress = move |detail: Option<&str>| {
                if busy.try_get_untracked().is_none() {
                    return false;
                }
                if let Some(detail) = detail {
                    preparation_detail.set(detail.to_owned());
                } else {
                    preparation_progress.update(|(done, _)| *done += 1);
                }
                true
            };
            let result =
                run_files_progress(&pairing, &batches, &files, count, Some(&progress)).await;
            if busy.try_get_untracked().is_none() {
                return;
            }
            match result {
                Ok((groups, seed_rows, failure_rows)) => {
                    let mut all_failures = excluded_rows.clone();
                    all_failures.extend(failure_rows);
                    let (map, display_points) = inspect_processed(&groups).await;
                    if busy.try_get_untracked().is_none() {
                        return;
                    }
                    coverage.set(map);
                    points.set(display_points);
                    processed.set(groups);
                    seeds.set(seed_rows);
                    failures.set(all_failures);
                    if processed.with(Vec::is_empty) {
                        current.set(StepIndex(1));
                        message.set(Some("No photos could be processed. Check the excluded files below and try an original RAW+JPEG pair.".to_owned()));
                    } else {
                        current.set(StepIndex(3));
                        message.set(Some(
                            "Saving the prepared samples on this device…".to_owned(),
                        ));
                        let draft = ContributionDraft {
                            files: draft_files.get_untracked(),
                            batches: batches.groups().to_vec(),
                            version: PREPARED_DRAFT_VERSION,
                            snapshot_version: Some(snapshot_version.get_untracked()),
                        };
                        let saved =
                            save_prepared(draft_store, processed, seeds, failures, &draft).await;
                        if busy.try_get_untracked().is_none() {
                            return;
                        }
                        prepared_saved.set(saved.is_ok());
                        if saved.is_err() {
                            draft_unavailable.set(true);
                            message.set(Some("These samples could not be saved on this device. They are still available for review. Try saving them again before sending.".to_owned()));
                        } else {
                            message.set(None);
                        }
                    }
                }
                Err(error) => {
                    message.set(Some(error));
                    current.set(StepIndex(1));
                }
            }
            busy.set(false);
        });
    };

    let retry_affected = move |_: web_sys::MouseEvent| {
        if busy.get_untracked()
            || frozen.get_untracked()
            || !prepared_saved.get_untracked()
            || required_blocked.get_untracked()
            || current.get_untracked() != StepIndex(3)
        {
            return;
        }
        let Some(pairing) = plan.get_untracked() else {
            return;
        };
        let old_failures = failures.get_untracked();
        let pairing = retry_pairing(&pairing, &old_failures);
        let batches = batches.get_untracked();
        let mut excluded_rows: Vec<_> = old_failures
            .iter()
            .filter(|row| row.kind.is_render_exclusion())
            .cloned()
            .collect();
        merge_failure_rows(&mut excluded_rows, batches.unresolved_rows());
        let pairing = without_excluded_renders(&pairing, &excluded_rows);
        if pairing.groups.is_empty() {
            return;
        }
        let files = all_files.get_untracked();
        let count = worker_count.get_untracked().max(1);
        let old = RestoredPrepared {
            groups: processed.get_untracked(),
            seeds: seeds.get_untracked(),
            failures: old_failures,
        };
        let old_count = old.groups.len() as u32;
        let total = pairing.groups.len();
        busy.set(true);
        current.set(StepIndex(2));
        preparation_progress.set((0, total));
        preparation_detail.set(String::new());
        message.set(Some(
            "Retrying only affected captures. Your other prepared samples are unchanged."
                .to_owned(),
        ));
        spawn_local(async move {
            let progress = move |detail: Option<&str>| {
                if busy.try_get_untracked().is_none() {
                    return false;
                }
                if let Some(detail) = detail {
                    preparation_detail.set(detail.to_owned());
                } else {
                    preparation_progress.update(|(done, _)| *done += 1);
                }
                true
            };
            let result =
                run_files_progress(&pairing, &batches, &files, count, Some(&progress)).await;
            if busy.try_get_untracked().is_none() {
                return;
            }
            match result {
                Ok((groups, seed_rows, failure_rows)) => {
                    let fresh = RestoredPrepared {
                        groups,
                        seeds: seed_rows,
                        failures: failure_rows,
                    };
                    let retry = merge_retry(old, fresh, &pairing);
                    if retry.replaced == 0 {
                        message.set(Some("No affected capture could be replaced without losing accepted JPEGs. Existing prepared samples are unchanged.".to_owned()));
                    } else {
                        let draft = ContributionDraft {
                            files: draft_files.get_untracked(),
                            batches: batches.groups().to_vec(),
                            version: PREPARED_DRAFT_VERSION,
                            snapshot_version: Some(snapshot_version.get_untracked()),
                        };
                        let (map, display_points) = inspect_processed(&retry.snapshot.groups).await;
                        if busy.try_get_untracked().is_none() {
                            return;
                        }
                        let saved = save_retry(draft_store, old_count, &retry, &draft).await;
                        if busy.try_get_untracked().is_none() {
                            return;
                        }
                        match saved {
                            Ok(()) => {
                                coverage.set(map);
                                points.set(display_points);
                                processed.set(retry.snapshot.groups);
                                seeds.set(retry.snapshot.seeds);
                                failures.set(retry.snapshot.failures);
                                message.set(Some(format!(
                                    "Reprepared {} of {total} affected captures. Other prepared samples are unchanged.",
                                    retry.replaced
                                )));
                            }
                            Err(error) => message.set(Some(format!("Could not save the retry. Existing prepared samples are unchanged: {error}"))),
                        }
                    }
                }
                Err(error) => message.set(Some(error)),
            }
            current.set(StepIndex(3));
            busy.set(false);
        });
    };

    let batch_serial = move |id: BatchId| {
        batches.with_untracked(|set| {
            let group = set.get(id)?;
            if !group.serial_opt_in || group.dr_priority.is_some() {
                return None;
            }
            seeds.with_untracked(|rows| {
                let seed = rows.iter().find(|row| group.raws.contains(&row.name))?;
                parsed_metadata.with_value(|files| {
                    files
                        .iter()
                        .find(|(name, _)| name == &seed.name)
                        .and_then(|(_, metadata)| serial_ascii_from_metadata(metadata))
                })
            })
        })
    };
    let finish_local = move |summary: SentSummary, was_discarded: bool, recorded: usize| {
        confirmation_notice.set((recorded > 0).then(|| {
            format!(
                "Camera confirmation recorded for {recorded} {}.",
                if recorded == 1 { "camera" } else { "cameras" },
            )
        }));
        sent_summary.set(Some(summary));
        discarded.set(was_discarded);
        message.set(None);
        draft_complete.set(true);
        batches.update(BatchSet::finish);
        journal.set(None);
        processed.set(Vec::new());
        seeds.set(Vec::new());
        all_files.set(Vec::new());
        parsed_metadata.set_value(Vec::new());
        points.set(Vec::new());
        current.set(StepIndex(5));
        busy.set(false);
    };
    let upload = move |retry_rejected: bool| {
        if busy.get_untracked() || draft_complete.get_untracked() {
            return;
        }
        let existing = journal.get_untracked();
        let set = batches.get_untracked();
        let version = snapshot_version.get_untracked();
        let catalog = catalog.get_untracked();
        if existing.is_none() {
            if processed.with_untracked(Vec::is_empty) {
                return;
            }
            if !missing_required_values_for_prepared(
                &set,
                catalog.as_ref(),
                catalog_attempted.get_untracked(),
            )
            .is_empty()
            {
                message.set(Some(
                    "A camera setting needs a valid value before sending.".to_owned(),
                ));
                current.set(StepIndex(1));
                return;
            }
            if let Err(error) = validate_batch_sims(&set, catalog.as_ref()) {
                message.set(Some(error));
                return;
            }
        }
        let selected_confirmations = manual_envelopes.get_untracked();
        let draft = ContributionDraft {
            files: draft_files.get_untracked(),
            batches: set.groups().to_vec(),
            version: PREPARED_DRAFT_VERSION,
            snapshot_version: Some(version),
        };
        busy.set(true);
        pause_requested.set(false);
        message.set(Some("Preparing your approved samples…".to_owned()));
        spawn_local(async move {
            let result = async {
                let profile = session_context.require_profile().await
                    .ok_or_else(|| "Sign in was cancelled. Your prepared samples are still here.".to_owned())?;
                let session = webauthn::SendSession::capture(&profile).await?;
                let (approved, start_draft) = match existing {
                    Some(journal) => (journal, None),
                    None => {
                        if !prepared_saved.get_untracked() {
                            message.set(Some("Saving prepared samples on this device…".to_owned()));
                            save_prepared(draft_store, processed, seeds, failures, &draft).await?;
                            prepared_saved.set(true);
                        }
                        let mut worker = PrepWorker::spawn()?;
                        let mut approved = Vec::new();
                        let mut active = BTreeSet::new();
                        for group in set.groups().iter().filter(|group| group.is_sent()) {
                            if pause_requested.try_get_untracked().unwrap_or(true) { return Ok(false); }
                            let groups = processed.with_untracked(|groups| groups.iter().filter(|prepared| prepared.batch == group.id).cloned().collect::<Vec<_>>());
                            let images = prepared_images(&groups).await?;
                            if images.is_empty() { continue; }
                            let settings = group_settings_for(group, &images, version, catalog.as_ref())
                                .map_err(|error| format!("Batch {}: {error}", group.id.0))?;
                            active.insert(settings.body.clone());
                            message.set(Some(format!("Preparing batch {} for sending…", approved.len() + 1)));
                            let with_serial = batch_serial(group.id).is_some();
                            if with_serial && draft.files.is_empty() {
                                return Err("The original files could not be saved on this device. Turn off the optional camera serial sharing in Check groups, or save the original files and process again.".to_owned());
                            }
                            approved.push(ApprovedBatch::build(&mut worker, group.id, &settings, &images, with_serial).await?);
                        }
                        let confirmations = confirmations_to_send(selected_confirmations, &active)
                            .into_iter().map(|(id, envelope)| {
                                let label = manuals.with_untracked(|manuals| manuals.get(&id).map(|manual| format!("{} {}", manual.make, manual.model))).unwrap_or(id);
                                (label, envelope)
                            }).collect();
                        (SendJournal::new(approved, confirmations)?, Some(serde_json::to_string(&draft).map_err(|err| err.to_string())?))
                    }
                };
                let store = draft_store.with_value(|store| store.clone());
                contribution_send::drive(
                    &session, &store, &SendControl { journal, message, pause: pause_requested, reload: reload_required },
                    approved, start_draft,
                    async move |id, with_serial| {
                        let serial = if with_serial {
                            Some(batch_serial(id).ok_or_else(|| "An original camera serial authorized in this draft is no longer available. No changed batch was sent.".to_owned())?)
                        } else { None };
                        let blobs = processed.with_untracked(|groups| groups.iter().filter(|group| group.batch == id).flat_map(|group| group.blobs.iter().cloned()).collect::<Vec<_>>());
                        if blobs.is_empty() { return Err("The approved prepared samples are no longer available. Nothing else was sent.".to_owned()); }
                        let mut bytes = Vec::with_capacity(blobs.len());
                        for blob in blobs {
                            bytes.push(blob.bytes().await?);
                        }
                        Ok((bytes, serial))
                    },
                    retry_rejected,
                ).await
            }.await;
            if busy.try_get_untracked().is_none() {
                return;
            }
            match result {
                Ok(true) => {
                    let approved = journal.get_untracked().expect("completed send journal");
                    let clear = draft_store.with_value(ContributionDraftStore::clear);
                    if wasm_bindgen_futures::JsFuture::from(clear).await.is_ok() {
                        if busy.try_get_untracked().is_some() {
                            finish_local(
                                approved.summary(),
                                false,
                                approved.confirmation_counts().0,
                            );
                        }
                        return;
                    }
                    message.set(Some("Your photos were received, but the local draft could not be cleared. Resume to finish clearing it; nothing will be sent again.".to_owned()));
                }
                Ok(false) => message.set(Some(
                    if pause_requested.get_untracked() {
                        "Sending paused. You can close this page and resume later."
                    } else if journal.with_untracked(|saved| saved.as_ref().is_some_and(SendJournal::has_exhausted_rejections)) {
                        "All other approved batches have been processed. Batches that reached their attempt limit are still saved; retry them after the original send expires. No new send will be started automatically for them."
                    } else {
                        "All other approved batches have been processed. Rejected batches are still saved here; retry them after the issue is resolved, or discard the unsent remainder."
                    }.to_owned(),
                )),
                Err(error) => message.set(Some(error)),
            }
            busy.set(false);
        });
    };
    let discard = move |_| {
        if busy.get_untracked() || !window().confirm_with_message(
            "Discard the unsent local draft? Anything already received (including an in-flight request) stays in Your contributions."
        ).unwrap_or(false) { return; }
        busy.set(true);
        spawn_local(async move {
            let pending = draft_store.with_value(ContributionDraftStore::clear);
            if wasm_bindgen_futures::JsFuture::from(pending).await.is_err() {
                message.set(Some(
                    "Could not discard the local draft. Try again.".to_owned(),
                ));
                busy.set(false);
                return;
            }
            let (summary, recorded) = journal.with_untracked(|journal| {
                journal
                    .as_ref()
                    .map(|journal| (journal.summary(), journal.confirmation_counts().0))
                    .unwrap_or((
                        SentSummary {
                            renders: 0,
                            deferred: 0,
                            cameras: 0,
                            priority: 0,
                        },
                        0,
                    ))
            });
            journal_error.set(false);
            finish_local(summary, true, recorded);
        });
    };

    let download_payload = move |_| {
        let set = batches.get_untracked();
        let payload = processed.with(|groups| serde_json::json!({
            "format": "looklab-payload-view/1",
            "authoritative": false,
            "note": "A convenience view, not a trust anchor. Verify the request body actually sent against the HAR.",
            "batches": set.groups().iter().filter(|group| group.is_sent()).map(|group| serde_json::json!({
                "body": group.fields.body,
                "firmware": group.fields.firmware,
                "sim": group.fields.sim,
                "controls": group.fields.controls,
                "raws": group.raws,
                "serial": group.serial_opt_in,
            })).collect::<Vec<_>>(),
            "images": groups
                .iter()
                .flat_map(|group| group.images.iter())
                .map(|image| serde_json::json!({
                    "metadata": image.metadata,
                    "removed": image.removed,
                    "blob_bytes": image.blob_len,
                    "rerender_group": image.rerender_group,
                }))
                .collect::<Vec<_>>(),
        }));
        let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
        if let Err(error) = download("looklab-payload.json", text.as_bytes(), "application/json") {
            message.set(Some(error));
        }
    };

    let download_seeds = move |_| {
        let entries = seeds
            .get()
            .into_iter()
            .map(|row| {
                let key = LocalImageKey::new(&row.name)
                    .ok_or_else(|| format!("Invalid local RAW key: {}", row.name))?;
                let members = row
                    .accepted_jpegs
                    .map(|names| {
                        names
                            .into_iter()
                            .map(|name| {
                                LocalImageKey::new(&name)
                                    .ok_or_else(|| format!("Invalid local JPEG key: {name}"))
                            })
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()?;
                Ok((key, row.seed, members))
            })
            .collect::<Result<Vec<_>, String>>();
        let entries = match entries {
            Ok(entries) => entries,
            Err(error) => {
                message.set(Some(error));
                return;
            }
        };
        match looklab_wasm::build_seed_file(PRIOR_VERSION, &entries) {
            Ok(json) => {
                if let Err(error) =
                    download("looklab-seeds.json", json.as_bytes(), "application/json")
                {
                    message.set(Some(error));
                }
            }
            Err(error) => message.set(Some(error.to_string())),
        }
    };

    view! {
        <div class="contribute-page">
        <header class="contribute-intro" class:contribution-active=move || stage.get() != Stage::Drop>
            <p class="eyebrow">"What helping takes"</p>
            <h1>"Help build looks"</h1>
            <p class="lede">"Your photos never leave this device. We extract the aesthetic, and you see exactly what's sent before it goes."</p>
            <p>"There's nothing to send us. Your browser reads the photos here and sends only color samples and photo details (camera, lens, settings and month taken), after you review them. Large folders are fine."</p>
            <p>"Shared samples are how we measure a look. Use the JPEG straight from the camera. A straight-from-camera JPEG shows how the camera rendered its RAW; an edited or exported JPEG shows your edit, so it can't measure the camera's look."</p>
            <p>"Made your own look in an editing app? "<a href=crate::base::site_url("/community/propose?kind=lut_look")>"Add it as a custom look instead"</a>"."</p>
        </header>
        <p class="notice" hidden=move || !no_platform_store.get()>{crate::ui::PLATFORM_STORE_UNDETECTED_NOTICE}</p>
        {(!available).then(crate::ui::preview_notice)}
        <section class="ways-to-help" hidden=move || stage.get() != Stage::Drop>
            <h2>"Ways to help"</h2>
            <div class="help-grid">
                {HelpWay::ALL.into_iter().map(|way| {
                    let guide = way.guide();
                    view! {
                        <button
                            type="button"
                            class="help-card help-card-button"
                            aria-label=guide.title
                            aria-haspopup="dialog"
                            disabled=move || busy.get() || !draft_loaded.get() || enumerating.get().is_some()
                            on:click=move |_| {
                                selected_help.set(way);
                                help_open.set(true);
                            }
                        >
                            <span class="help-meta">{guide.time} " · " {guide.impact.label()}</span>
                            <span class="help-title">{guide.title}</span>
                            <span class="help-description">{guide.description}</span>
                        </button>
                    }
                }).collect_view()}
            </div>
        </section>
        {move || view! {
            <HelpWalkthrough
                way=selected_help.get()
                open=help_open
                on_choose=on_help_choose
            />
        }}
        <Stepper
            current
            furthest
            steps=["Add photos", "Check groups", "Process", "Review", "Send", "Done"]
                .into_iter()
                .map(|title| WizardStep { title: title.to_owned(), summary: None })
                .collect()
            summaries=Signal::derive(move || {
                let pairs = plan.with(|plan| plan.as_ref().map(|plan| plan.groups.len()).unwrap_or(0));
                let samples = coverage.with(|map| map.as_ref().map_or(0, |map| map.total_samples));
                vec![
                    Some(format!("{pairs} {}", if pairs == 1 { "pair" } else { "pairs" })),
                    Some(format!("{pairs} {}", if pairs == 1 { "group" } else { "groups" })),
                    coverage.with(|map| map.as_ref().map(|map| format!("{} {} processed", map.images, if map.images == 1 { "render" } else { "renders" }))),
                    (samples > 0).then(|| format!("{samples} samples")),
                    sent_summary.get().map(|sent| format!("{} {}", sent.renders, if sent.renders == 1 { "render" } else { "renders" })),
                    None,
                ]
            })
            locked=Signal::derive(move || busy.get() || frozen.get() || !draft_loaded.get() || enumerating.get().is_some() || draft_complete.get())
            finished=Signal::derive(move || draft_complete.get())
            can_advance=Signal::derive(move || {
                !required_blocked.get()
                    && !busy.get()
                    && (matches!(stage.get(), Stage::Inspector)
                        || (stage.get() == Stage::Processing && preparation_ready()))
            })
            blocked_beyond=Signal::derive(move || (!frozen.get() && required_blocked.get()).then_some(1_usize))
        />
        {move || (stage.get() != Stage::Send).then(|| message.get()).flatten().map(|text| view! { <p class="notice" role="status">{text}</p> })}
        {move || draft_unavailable.get().then(|| view! {
            <p class="notice">"This browser couldn't keep all of your local draft. Keep the originals. To send, the prepared samples and send progress must be saved."</p>
        })}
        {move || consent_guard_warning.get().map(|text| view! { <p class="notice" role="status">{text}</p> })}

        <section class="step" hidden=move || stage.get() != Stage::Drop>
            <h2>"Drop files or a folder"</h2>
            <DropZone
                on_files
                file_picker
                enumerating
                accept=crate::files::camera_originals_accept_attribute()
                disabled=Signal::derive(move || busy.get() || !draft_loaded.get())
                prompt="Drop RAW+JPEG files or a folder here. Photos stay on this device, even when you send color samples.".to_owned()
            />
            {move || intake_progress.get().map(|text| view! { <p class="notice" role="status">{text}</p> })}
            {move || journal_error.get().then(|| view! { <button on:click=discard disabled=move || busy.get()>"Discard unreadable local draft"</button> })}
            <p>"Re-rendered a RAW? Drop the RAW, its original camera JPEG and its re-rendered JPEGs together in one upload so we can link them as one capture. Separate uploads of the same RAW count as separate captures."</p>
            <p>"Sharing recipe renders? If you have one, include a built-in look JPEG with default settings from the same RAW in the same upload. At the next calibration release this lets us pin the photo's exposure and measure the recipe's effect separately."</p>
            <p class="muted">"Your files, settings and prepared samples stay in a local draft in this browser. Keep your originals in case browser storage is cleared."</p>
        </section>

        <section class="step" hidden=move || stage.get() != Stage::Confirm>
            <h2>"Check the groups"</h2>
            {move || {
                let files = all_files.with(Vec::len);
                (files > 0).then(|| {
                    let bytes: u64 = all_files.with(|files| files.iter().map(LocalFile::size).sum());
                    view! {
                        <p class="drop-summary">{format!(
                            "{files} {} on this device, {}. Nothing uploaded yet.",
                            if files == 1 { "file" } else { "files" },
                            format_bytes(bytes),
                        )}</p>
                    }
                })
            }}
            {move || plan.get().map(|pairing| view! {
                <Pairing plan=pairing batches=batches catalog=catalog/>
            })}
            <p>"Photos with matching camera model, firmware, built-in look and readable rendering settings form a batch. Select a batch to check its settings, or leave out batches with unresolved or unsupported settings. Large selections can be sent together after one review."</p>
            <Show when=move || batches.with(|set| set.monochrome_tally().total > 0)>
                    <div class="monochrome-consent">
                        <p class="warn" role="status">{move || {
                            let tally = batches.with(BatchSet::monochrome_tally);
                            format!(
                                "This selection has {} B&W {}: {} included for monochrome model development, {} left out.",
                                tally.total,
                                if tally.total == 1 { "render" } else { "renders" },
                                tally.included,
                                tally.excluded(),
                            )
                        }}</p>
                        <label>
                            <input type="checkbox"
                                prop:checked=move || batches.with(BatchSet::monochrome_tally).consent() == MonochromeConsent::All
                                prop:indeterminate=move || batches.with(BatchSet::monochrome_tally).consent() == MonochromeConsent::Partial
                                on:change=move |event| {
                                    let selected = event_target_checked(&event);
                                    if !selected && !guard_consent() {
                                        consent_guard_warning.set(Some(
                                            "This browser couldn't save your B&W choice. Reloading may not keep it.",
                                        ));
                                    }
                                    batches.update(|set| set.set_monochrome_consent(selected));
                                    invalidate_preparation.run(());
                                }/>
                            " Contribute all B&W renders in this selection for monochrome model development"
                        </label>
                        {move || (batches.with(BatchSet::monochrome_tally).consent() == MonochromeConsent::Partial).then(|| view! {
                            <p class="muted">
                                "This draft was saved with only some B&W renders selected, so the box shows a partial state. Nothing changes until you click it."
                            </p>
                        })}
                        <p class="muted">
                            "Applies to every B&W batch in this selection; colour photos are unaffected. looklab keeps included B&W renders for up to 180 days to develop and validate monochrome response, toning and uncertainty. It deletes them after that unless they enter monochrome analysis. You can withdraw them at any time. No published Look is promised, and they never affect colour fits."
                        </p>
                    </div>
            </Show>
            {move || {
                let missing = required_missing.get();
                let renders = batches.with(|set| missing.iter().filter_map(|missing| set.get(missing.batch)).map(|group| group.renders.len()).sum::<usize>());
                let count = missing.len();
                (!missing.is_empty()).then(|| view! {
                    <div class="required-fields" id="required-fields" role="alert">
                        <p>"These batches have missing or invalid settings, or valid settings that looklab cannot currently use for colour fitting. Check:"</p>
                        <ul>
                            {missing.into_iter().map(|missing| {
                                let MissingRequired { batch, fields, problems } = missing;
                                view! {
                                    <li>
                                        <span>{format!("Batch {}: ", batch.0)}</span>
                                        {fields.into_iter().map(|field| {
                                            let key = field.key;
                                            let label = if field.choices.is_empty() {
                                                control_label(&key)
                                            } else {
                                                format!("{} ({})", control_label(&key), field.choices)
                                            };
                                            let field_id = unmapped_field_id(batch, &key);
                                            view! {
                                                <button type="button" class="required-field"
                                                    data-key=key.clone()
                                                    aria-controls=field_id
                                                    on:click=move |_| {
                                                        selected_batch.set(Some(batch));
                                                        focus_field.set(Some((batch, key.clone())));
                                                    }>{label}</button>
                                                " "
                                            }
                                        }).collect_view()}
                                        {(!problems.is_empty()).then(|| view! {
                                            <ul class="muted">
                                                {problems.into_iter().map(|problem| view! { <li>{problem}</li> }).collect_view()}
                                            </ul>
                                        })}
                                    </li>
                                }
                            }).collect_view()}
                        </ul>
                        <p>"If you don't know a setting or the actual render uses an unsupported setting, leave those batches out and prepare the remaining photos instead."</p>
                        <button type="button" disabled=move || busy.get() on:click=move |_| {
                            let missing = required_missing.get_untracked();
                            batches.update(|set| set.leave_unresolved(&missing));
                            invalidate_preparation.run(());
                        }>{format!("Leave out {count} {} ({renders} {})", if count == 1 { "unresolved batch" } else { "unresolved batches" }, if renders == 1 { "render" } else { "renders" })}</button>
                    </div>
                })
            }}
            {move || {
                let (count, renders) = batches.with(BatchSet::unresolved_counts);
                (count > 0).then(|| view! {
                    <div class="notice" role="status">
                        <p>{format!("{count} {} ({renders} {}) left out due to unresolved or unsupported settings. These renders will not be prepared or sent.", if count == 1 { "batch" } else { "batches" }, if renders == 1 { "render" } else { "renders" })}</p>
                        <button type="button" disabled=move || busy.get() on:click=move |_| {
                            batches.update(BatchSet::restore_unresolved);
                            invalidate_preparation.run(());
                        }>"Restore all left-out batches"</button>
                    </div>
                })
            }}
            {move || (batches.with(BatchSet::sendable_count) == 0 && !busy.get()).then(|| view! {
                <p class="notice">"No batches are selected for photo preparation."</p>
            })}
            {move || {
                let groups = batches.with(BatchSet::sendable_count);
                (groups > DEFAULT_MAX_BATCHES).then(|| view! {
                    <p class="notice" role="status">{format!(
                        "This selection contains {groups} batches. They will be sent automatically in smaller requests after one review."
                    )}</p>
                })
            }}
            {move || {
                let rows = failures.get();
                (!rows.is_empty()).then(|| view! {
                    <section class="excluded" aria-label="Excluded files">
                        <h3>"Files left out"</h3>
                        {excluded_files(rows)}
                    </section>
                })
            }}
            <Disclosure summary="Processing options".to_owned()>
            <label for="workers">"Parallel processing tasks"</label>
            <select id="workers" on:change=move |event| {
                worker_count.set(event_target_value(&event).parse().unwrap_or(1))
            }>
                {(1..=max_worker_count()).map(|count| view! {
                    <option value=count.to_string() selected=count == worker_count.get_untracked()>{count}</option>
                }).collect_view()}
            </select>
            <p class="muted">"Large captures may be processed one at a time to limit memory use. More parallel tasks use more memory."</p>
            </Disclosure>
            <button class="button-primary" on:click=process
                disabled=move || busy.get() || required_blocked.get() || batches.with(BatchSet::sendable_count) == 0
                aria-describedby=move || required_blocked.get().then_some("required-fields")>"Process locally"</button>
            <h3>"Batches"</h3>
            <ul class="batch-list" aria-label="Batches">
                {move || {
                    let _ = batch_epoch.get();
                    let set = batches.get_untracked();
                    set.groups().iter().map(|group| {
                        let id = group.id;
                        let title = move || {
                            batches.with(|set| {
                                set.get(id).map_or_else(String::new, |group| {
                                    let photos = group.raws.len();
                                    let status = if group.excluded_unresolved.is_some() { " — left out (settings)" } else { "" };
                                    format!("Batch {}: {photos} {}, {}{status}", id.0, if photos == 1 { "photo" } else { "photos" }, if group.fields.sim.is_empty() { "no look set".to_owned() } else { title_case_words(&group.fields.sim) })
                                })
                            })
                        };
                        view! {
                            <li>
                                <button type="button" class="batch-choice"
                                    class:selected=move || selected_batch.get() == Some(id)
                                    aria-pressed=move || if selected_batch.get() == Some(id) { "true" } else { "false" }
                                    on:click=move |_| selected_batch.set(Some(id))
                                >
                                    <span class="batch-choice-title">{title}</span>
                                    <span class="batch-choice-meta">{move || batches.with(|set| {
                                        set.get(id).map(|group| group.raws.join(", ")).unwrap_or_default()
                                    })}</span>
                                </button>
                            </li>
                        }
                    }).collect_view()
                }}
            </ul>
            {move || {
                let _ = batch_epoch.get();
                let set = batches.get_untracked();
                let Some(id) = selected_batch.get() else {
                    return view! { <p class="muted">"No batches yet. Add photos to build them."</p> }.into_any();
                };
                if set.get(id).is_none() {
                    return view! { <p class="muted">"No batches yet. Add photos to build them."</p> }.into_any();
                }
                let first = set.groups().first().map(|group| group.id) == Some(id);
                let firmware_ids = plan.with(|plan| {
                    let mut ids = Vec::new();
                    if let Some(plan) = plan {
                        for fact in &plan.facts {
                            if let Some(tag) = &fact.render_tag {
                                let id = tag.firmware_id.as_str().to_owned();
                                if !ids.contains(&id) {
                                    ids.push(id);
                                }
                            }
                        }
                    }
                    ids
                });
                let heading = move || {
                    batches.with(|set| {
                        set.get(id).map_or_else(String::new, |group| {
                            let look = if group.fields.sim.is_empty() {
                                "no look set".to_owned()
                            } else {
                                title_case_words(&group.fields.sim)
                            };
                            let renders = group.renders.len();
                            format!("Batch {}: {look}, {renders} {}", id.0, if renders == 1 { "render" } else { "renders" })
                        })
                    })
                };
                view! {
                    <div class="batch-detail">
                        <h3>{heading}</h3>
                        <p class="muted">{move || {
                            let siblings = batches.with(|set| {
                                set.get(id).map(|group| group.siblings.clone()).unwrap_or_default()
                            });
                            if siblings.is_empty() {
                                "Settings entered here apply to every render in this batch. Only enter a missing value if it was used for all of them.".to_owned()
                            } else {
                                let names = siblings
                                    .iter()
                                    .map(|sibling| format!("Batch {}", sibling.0))
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                format!("Settings entered here apply to every render in this batch and to {names}. Only enter a missing value if it was used for all of them.")
                            }
                        }}</p>
                        <BatchEditor id=id first=first batches=batches catalog=catalog firmware_ids=firmware_ids on_camera_change=revalidate_camera/>
                    </div>
                }.into_any()
            }}
        </section>

        <section class="step" hidden=move || stage.get() != Stage::Processing>
            <h2>"Local preparation"</h2>
            {move || {
                if busy.get() {
                    let (done, total) = preparation_progress.get();
                    let total = total.max(1);
                    view! {
                        <p role="status">{format!("Processing photo {} of {total}", (done + 1).min(total))}</p>
                        <progress aria-label="Processing photos" value=done.to_string() max=total.to_string()></progress>
                        <p role="status">{move || preparation_detail.get()}</p>
                        <p>"Extracting samples locally. Your photos stay on this device."</p>
                    }.into_any()
                } else if preparation_ready() {
                    view! {
                        <p role="status">"Local preparation is complete."</p>
                    }.into_any()
                } else {
                    view! {
                        <p role="status">"Preparation is incomplete. Return to Check groups to try again."</p>
                    }.into_any()
                }
            }}
            {move || coverage.get().map(|map| view! { <CoverageMapView map/> })}
        </section>
        <section class="step" hidden=move || stage.get() != Stage::Inspector>
            <h2>"Review what's sent"</h2>
            {move || processed.with(|groups| {
                (!groups.is_empty()).then(|| {
                    let counts = batches.with(|set| prepared_render_counts(groups, set));
                    let bytes: usize = groups.iter().flat_map(|group| &group.images).map(|image| image.blob_len).sum();
                    view! {
                        <p class="payload-summary">{format!(
                            "{} samples from {}, {:.0} KB. No pixels, no location.",
                            coverage.with(|map| map.as_ref().map_or(0, |map| map.total_samples)),
                            counts.describe(),
                            bytes as f64 / 1024.0,
                        )}</p>
                        {(counts.monochrome > 0).then(|| view! {
                            <p class="muted">"Included B&W renders are for monochrome model development for up to 180 days, not colour fitting."</p>
                        })}
                        {(counts.priority > 0).then(|| view! {
                            <p class="muted">"DR-P recorded; not yet used in fitting or matching. These samples and evidence are retained for up to 180 days to investigate the mode."</p>
                        })}
                    }
                })
            })}
            {move || coverage.get().map(|map| view! { <CoverageMapView map/> })}
            {move || {
                let mut rows = failures.get();
                let (count, renders) = batches.with(BatchSet::unresolved_counts);
                merge_failure_rows(&mut rows, batches.with(BatchSet::unresolved_rows));
                let alignment_omissions = rows.iter().filter(|row| row.kind == FailureKind::Alignment).count();
                (!rows.is_empty()).then(|| view! {
                    <section class="excluded" aria-label="Excluded files">
                        <h3>"Files left out"</h3>
                        {(count > 0).then(|| view! {
                            <p>{format!("{count} {} ({renders} {}) left out due to unresolved or unsupported settings.", if count == 1 { "batch" } else { "batches" }, if renders == 1 { "render" } else { "renders" })}</p>
                        })}
                        {(alignment_omissions > 0).then(|| view! {
                            <p>{format!("{alignment_omissions} {} failed alignment and were left out.", if alignment_omissions == 1 { "JPEG" } else { "JPEGs" })}</p>
                            <p>"After sending the accepted photos, you can try an omitted JPEG with its original RAW as a new, separate contribution. Do not resubmit the already accepted JPEGs."</p>
                        })}
                        {excluded_files(rows)}
                    </section>
                })
            }}
            <div hidden=move || frozen.get() || !plan.with(|plan| plan.as_ref().is_some_and(|plan| {
                failures.with(|rows| plan.groups.iter().any(|pair| is_retry_affected(pair, rows)))
            }))>
                <p>"Retrying prepares every eligible JPEG paired with an affected RAW together, using fresh shared samples. It does not reprocess unaffected captures or change approved contributions."</p>
                <button type="button" on:click=retry_affected
                    disabled=move || busy.get() || frozen.get() || !prepared_saved.get() || required_blocked.get()>
                    "Retry affected captures"
                </button>
            </div>
            <Disclosure summary="See exactly what's sent".to_owned()>
            <h3>"Payload inspector"</h3>
            <p>
                "Samples cannot be turned back into a photo, but someone who has the original could match them. No account or IP address is stored."
            </p>
            <p>"The views below show samples without their positions in your photo."</p>
            <div class="inspector-canvases">
                <ColourCloud points=points/>
                <SamplesImage points=points/>
            </div>
            {move || processed.with(|groups| {
                let total: usize = groups.iter().flat_map(|group| group.images.iter()).map(|image| image.blob_len).sum();
                let source: u64 = groups.iter().map(|group| group.bytes_in).sum();
                view! {
                    <p>
                        {format!("{} bytes on disk → {} bytes of samples in {} image(s).", source, total, groups.iter().map(|group| group.images.len()).sum::<usize>())}
                    </p>
                }
            })}
            <h3>"Metadata sent"</h3>
            <table class="data-table">
                <thead><tr><th scope="col">Field</th><th scope="col">Value</th></tr></thead>
                <tbody>
                    {move || {
                        let source_sizes = all_files.with(|files| files.iter().map(|file| (file.name().to_owned(), file.size())).collect::<HashMap<_, _>>());
                        processed.with(|groups| {
                            let source_sizes = &source_sizes;
                            groups.iter().flat_map(|group| group.images.iter().enumerate().map(move |(index, image)| {
                        let rows = metadata_rows(image);
                        let jpeg_name = group.renders.get(index).map(RenderFile::as_str);
                        let source_size = source_sizes.get(group.raw.as_str()).copied().unwrap_or(0)
                            + jpeg_name.and_then(|name| source_sizes.get(name)).copied().unwrap_or(0);
                        view! {
                            <tr class="group-row"><th scope="row" colspan="2">{jpeg_name.unwrap_or(&group.raw).to_owned()}</th></tr>
                            <tr><th scope="row">"Size before → after"</th><td>{format!("{source_size} bytes → {} bytes", image.blob_len)}</td></tr>
                            {rows.into_iter().map(|(key, value)| view! {
                                <tr><th scope="row">{key}</th><td>{value}</td></tr>
                            }).collect_view()}
                            {image.removed.iter().map(|field| view! {
                                <tr><th scope="row">{field.clone()}</th><td class="muted">"redacted (not sent)"</td></tr>
                            }).collect_view()}
                        }
                            })).collect_view()
                        })
                    }}
                </tbody>
            </table>
            <p>"Serial: sent once, converted to a keyed hash on arrival, never stored. Choose it per batch; each batch starts with serial sending off."</p>
            <ul class="batch-serial">
                {move || batches.get().groups().iter().filter(|group| group.is_sent() && group.dr_priority.is_none()).map(|group| {
                    let id = group.id;
                    let title = format!("Batch {}", id.0);
                    let has_serial = plan.with(|plan| plan.as_ref().is_some_and(|plan| batch_has_serial(plan, group)));
                    let checked = move || batches.with(|set| set.get(id).is_some_and(|group| group.serial_opt_in));
                    view! {
                        <li>
                            <span>{title}</span>
                            <label>
                                <input type="checkbox" prop:checked=checked disabled=!has_serial
                                    on:change=move |event| {
                                        let opt_in = event_target_checked(&event);
                                        batches.update(|set| set.set_serial(id, opt_in));
                                    }/>
                                {if has_serial { " Include my camera serial in this batch" } else { " No serial found in this batch" }}
                            </label>
                        </li>
                    }
                }).collect_view()}
            </ul>
            <p class="muted">
                "Download payload is a convenience view with a JSON rendering, not a trust anchor. To check what was actually sent, export the HAR and run "
                <code>"looklab verify-payload"</code> "."
            </p>
            <button on:click=download_payload>"Download payload (JSON, non-authoritative)"</button>
            <p>
                "Source: "
                <a href="https://github.com/skeet70/looklab">"looklab (AGPL-3.0-or-later)"</a>
                ". Prefer not to trust a served client? Use the CLI, which you can build from source."
            </p>
            <h3>"Timing"</h3>
            <table class="data-table">
                <thead><tr><th scope="col">"RAW / batch"</th><th scope="col">"Size before → after"</th><th scope="col">Time</th><th scope="col">Worker memory</th></tr></thead>
                <tbody>
                    {move || processed.with(|groups| groups.iter().map(|group| view! {
                        <tr>
                            <th scope="row">{format!("{} / batch {}", group.raw, group.batch.0)}</th>
                            <td>{format!("{} bytes → {} bytes", group.bytes_in, group.images.iter().map(|image| image.blob_len).sum::<usize>())}</td>
                            <td>{if group.millis > 0.0 { format!("{:.0} ms", group.millis) } else { "Shared preparation".to_owned() }}</td>
                            <td>{format!("{:.0} MiB", group.memory as f64 / (1024.0 * 1024.0))}</td>
                        </tr>
                    }).collect_view())}
                </tbody>
            </table>
            </Disclosure>
            <button class="button-primary" on:click=move |_| current.set(StepIndex(4))
                disabled=move || busy.get() || (!frozen.get() && prepared_required_blocked.get())>"Continue to send"</button>
        </section>
        <section class="step" hidden=move || stage.get() != Stage::Send>
            <h2>"Send your samples"</h2>
            <p>"Sign in or create a profile, then send the approved samples. Large selections are sent in smaller requests automatically. You can pause, close this page and resume later."</p>
            {move || (!frozen.get() && !prepared_required_blocked.get() && required_blocked.get()).then(|| view! {
                <p class="warn" role="status">
                    "Some previously prepared renders use valid camera settings that looklab cannot currently use for colour fitting. Your samples will be sent unchanged; batches the server rejects will remain in this draft, and sending will continue with the other valid batches."
                </p>
            })}
            {move || batches.with(|set| set.groups().iter().any(|group| group.is_sent() && group.dr_priority.is_some())).then(|| view! {
                <p>"By sending, you agree to retention of DR-P samples and recorded evidence for up to 180 days to investigate this camera mode. They will not be used in fitting or matching."</p>
            })}
            {move || {
                if frozen.get() { return ().into_any(); }
                let active = batches.with(active_bodies);
                let loaded = manuals.with(|manuals| {
                    manuals
                        .iter()
                        .filter(|(id, _)| active.contains(*id))
                        .map(|(id, manual)| (id.clone(), manual.clone()))
                        .collect::<Vec<_>>()
                });
                if loaded.is_empty() {
                    return ().into_any();
                }
                view! {
                    <fieldset disabled=move || busy.get() class="send-confirmations">
                    <Disclosure summary="Confirm your camera settings (optional)".to_owned()>
                        <p class="muted">
                            "Documented settings are not confirmed by camera owners yet. Check only the options you can see on your camera. Unchecked options are not counted. Your selected confirmations are sent separately after your photos."
                        </p>
                        {loaded.into_iter().map(|(id, manual)| {
                            let firmware_body = id.clone();
                            let initial_firmware = Signal::derive(move || {
                                batches.with(|set| {
                                    set.groups()
                                        .iter()
                                        .find(|group| {
                                            group.fields.body == firmware_body
                                                && !group.fields.firmware.is_empty()
                                        })
                                        .map(|group| group.fields.firmware.clone())
                                        .unwrap_or_default()
                                })
                            });
                            let key = id;
                            let on_change = Callback::new(
                                move |value: Option<ManualConfirmationEnvelope>| {
                                    if busy.get_untracked() || frozen.get_untracked() { return; }
                                    manual_envelopes.update(|envelopes| match value {
                                        Some(value) => {
                                            envelopes.insert(key.clone(), value);
                                        }
                                        None => {
                                            envelopes.remove(&key);
                                        }
                                    });
                                },
                            );
                            view! {
                                <ManualConfirmationPanel
                                    manual=manual
                                    initial_firmware=initial_firmware
                                    on_change=on_change
                                />
                            }
                        }).collect_view()}
                    </Disclosure>
                    </fieldset>
                }.into_any()
            }}
            {move || manual_error.get().map(|error| view! {
                <p class="muted">{format!("Documented camera settings could not be loaded: {error}")}</p>
            })}
            {(!available).then(crate::ui::preview_notice)}
            <button class="button-primary" on:click=move |_| upload(false) disabled=move || busy.get() || !available || reload_required.get()>{move || if !frozen.get() { "Send contribution" } else if journal.with(|saved| saved.as_ref().is_some_and(|saved| saved.has_pending())) { "Resume sending" } else { "Check receipts" }}</button>
            {move || journal.with(|saved| saved.as_ref().is_some_and(|saved| saved.rejected_photos() > 0 && !saved.has_pending())).then(|| view! {
                <button class="button-primary" on:click=move |_| upload(true) disabled=move || busy.get() || !available || reload_required.get()>"Retry rejected batches"</button>
            })}
            {move || busy.get().then(|| view! {
                <button on:click=move |_| pause_requested.set(true) disabled=move || pause_requested.get()>{move || if pause_requested.get() { "Pausing…" } else { "Pause after current batch" }}</button>
            })}
            {move || (frozen.get() && !busy.get()).then(|| view! {
                <button on:click=move |_| current.set(StepIndex(3)) disabled=move || processed.with(Vec::is_empty)>"Review approved samples"</button>
                <button on:click=discard>"Discard unsent remainder"</button>
            })}
            {move || reload_required.get().then(|| view! {
                <p class="warn" role="alert">
                    "This page or camera settings snapshot is out of date. Reload to reconcile the existing send. If the remaining approved batches still require a newer snapshot, discard only the unsent remainder and prepare those original photos again; received photos stay in Your contributions."
                </p>
                <button on:click=move |_| { let _ = window().location().reload(); }>"Reload page"</button>
            })}
            <button on:click=download_seeds>"Export seed file (SENSITIVE)"</button>
            <p class="warn">
                "The seed file reveals sampling order. It is never uploaded; keep it local."
            </p>
            {move || message.get().map(|text| view! { <p class="notice" role="status">{text}</p> })}
            {move || journal.with(|journal| journal.as_ref().map(|approved| {
                let (done, total) = approved.photo_counts();
                let rejected = approved.rejected_photos();
                let (recorded, confirmations) = approved.confirmation_counts();
                view! {
                    <div class="send-progress" role="status">
                        <p>{format!("{done} of {total} photos received; {rejected} rejected; {} pending", total - done - rejected)}</p>
                        <progress aria-label="Photos received" value=done.to_string() max=total.to_string()></progress>
                        {(confirmations > 0).then(|| view! { <p>{format!("{recorded} of {confirmations} optional camera confirmations received")}</p> })}
                        {approved.rejections().into_iter().map(|(id, count, reason)| {
                            let group = batches.with(|set| set.get(id).cloned());
                            let names = processed.with(|groups| groups.iter().filter(|group| group.batch == id).flat_map(|group| group.renders.iter().map(|render| render.as_str().to_owned())).collect::<Vec<_>>());
                            view! {
                                <details class="warn">
                                    <summary>{format!("Batch {} — {count} rejected photos: {}", id.0, reason.message())}</summary>
                                    {group.map(|group| view! {
                                        <p>{format!("{} · firmware {} · {}", group.fields.body, group.fields.firmware, group.fields.sim)}</p>
                                        <pre>{group.fields.controls}</pre>
                                    })}
                                    {(!names.is_empty()).then(|| view! {
                                        <ul>{names.into_iter().map(|name| view! { <li>{name}</li> }).collect_view()}</ul>
                                    })}
                                </details>
                            }
                        }).collect_view()}
                    </div>
                }
            }))}
        </section>
        <section class="step contribution-done" hidden=move || stage.get() != Stage::Done>
            <h2>{move || if discarded.get() { "Unsent draft discarded" } else { "Thanks, your samples are in" }}</h2>
            {move || discarded.get().then(|| view! { <p>"Anything already received stays in Your contributions."</p> })}
            {move || sent_summary.get().map(|sent| view! {
                <p class="done-summary">{format!(
                    "{} {} from {} {}.",
                    sent.renders, if sent.renders == 1 { "photo" } else { "photos" },
                    sent.cameras, if sent.cameras == 1 { "camera" } else { "cameras" },
                )}</p>
            })}
            {move || sent_summary.get().filter(|sent| sent.deferred > 0).map(|sent| view! {
                <p class="notice" role="status">{format!(
                    "{} B&W {} received, awaiting monochrome analysis. They never count as colour samples and are kept for up to 180 days for monochrome model development.",
                    sent.deferred, if sent.deferred == 1 { "render is" } else { "renders are" },
                )}</p>
            })}
            {move || sent_summary.get().filter(|sent| sent.priority > 0).map(|sent| view! {
                <p class="notice" role="status">{format!(
                    "{} DR-P renders received; not yet used in fitting or matching. Samples and maker-note evidence retained for up to 180 days.",
                    sent.priority,
                )}</p>
            })}
            {move || confirmation_notice.get().map(|text| view! {
                <p class="notice" role="status">{text}</p>
            })}
            <p>"Feedback arrives in Your contributions after processing."</p>
            <a class="button button-primary" href=crate::base::site_url("/me")>"Your contributions"</a>
            <section class="done-next" aria-labelledby="done-next-heading">
                <h3 id="done-next-heading">"Next way to help"</h3>
                <div class="help-grid">
                    {[HelpWay::WantedShots, HelpWay::Rerender].into_iter().map(|way| {
                        let guide = way.guide();
                        let href = match way {
                            HelpWay::WantedShots => crate::base::site_url("/contribute/wanted"),
                            _ => crate::base::site_url("/contribute"),
                        };
                        view! {
                            <a class="help-card help-card-link" href=href>
                                <span class="help-meta">{guide.time} " · " {guide.impact.label()}</span>
                                <span class="help-title">{guide.title}</span>
                                <span class="help-description">{guide.description}</span>
                            </a>
                        }
                    }).collect_view()}
                </div>
            </section>
            {move || {
                let rows = failures.get();
                (!rows.is_empty()).then(|| view! {
                    <section class="excluded" aria-label="Excluded files">
                        <h3>"Files left out"</h3>
                        {excluded_files(rows)}
                    </section>
                })
            }}
        </section>
        </div>
    }
}

#[derive(Clone, Copy)]
enum TextField {
    Body,
    Firmware,
    Sim,
    Target,
    CardId,
    CardVersion,
    Controls,
}

impl TextField {
    fn get(self, fields: &GroupFields) -> &String {
        match self {
            Self::Body => &fields.body,
            Self::Firmware => &fields.firmware,
            Self::Sim => &fields.sim,
            Self::Target => &fields.target,
            Self::CardId => &fields.card_firmware_id,
            Self::CardVersion => &fields.card_firmware_version,
            Self::Controls => &fields.controls,
        }
    }

    fn get_mut(self, fields: &mut GroupFields) -> &mut String {
        match self {
            Self::Body => &mut fields.body,
            Self::Firmware => &mut fields.firmware,
            Self::Sim => &mut fields.sim,
            Self::Target => &mut fields.target,
            Self::CardId => &mut fields.card_firmware_id,
            Self::CardVersion => &mut fields.card_firmware_version,
            Self::Controls => &mut fields.controls,
        }
    }
}

#[derive(Clone, Copy)]
enum FlagField {
    Recipe,
    Card,
}

impl FlagField {
    fn get(self, fields: &GroupFields) -> bool {
        match self {
            Self::Recipe => fields.recipe,
            Self::Card => fields.card,
        }
    }

    fn get_mut(self, fields: &mut GroupFields) -> &mut bool {
        match self {
            Self::Recipe => &mut fields.recipe,
            Self::Card => &mut fields.card,
        }
    }
}

#[component]
fn BatchEditor(
    id: BatchId,
    first: bool,
    batches: RwSignal<BatchSet>,
    catalog: RwSignal<Option<GroupCatalog>>,
    firmware_ids: Vec<String>,
    on_camera_change: Callback<(BatchId, String)>,
) -> impl IntoView {
    let suffix = if first {
        String::new()
    } else {
        format!("-{}", id.0)
    };
    let snapshot = batches
        .with_untracked(|set| set.get(id).cloned())
        .unwrap_or_default();
    let text = move |field: TextField| {
        move || {
            batches.with(|set| {
                set.get(id)
                    .map_or_else(String::new, |group| field.get(&group.fields).clone())
            })
        }
    };
    let write = move |field: TextField| {
        move |value: String| {
            batches.update(|set| {
                set.update(id, |group| {
                    *field.get_mut(&mut group.fields) = value.clone()
                })
            });
        }
    };
    let flag = move |field: FlagField| {
        move || batches.with(|set| set.get(id).is_some_and(|group| field.get(&group.fields)))
    };
    let write_flag = move |field: FlagField| {
        move |value: bool| {
            batches.update(|set| set.update(id, |group| *field.get_mut(&mut group.fields) = value));
        }
    };

    let body = text(TextField::Body);
    let firmware = text(TextField::Firmware);
    let sim = text(TextField::Sim);
    let target = text(TextField::Target);
    let card_firmware_id = text(TextField::CardId);
    let card_firmware_version = text(TextField::CardVersion);
    let controls = text(TextField::Controls);
    let source_controls = controls;
    let write_body = move |value: String| batches.update(|set| set.set_body_draft(id, value));
    let revalidate_body = move |value: String| {
        batches.update(|set| set.set_body(id, value.clone()));
        on_camera_change.run((id, value));
    };
    let write_firmware = write(TextField::Firmware);
    let write_sim = write(TextField::Sim);
    let write_target = write(TextField::Target);
    let write_card_id = write(TextField::CardId);
    let write_card_version = write(TextField::CardVersion);
    let write_controls = write(TextField::Controls);
    let recipe = flag(FlagField::Recipe);
    let card = flag(FlagField::Card);
    let write_recipe = write_flag(FlagField::Recipe);
    let write_card = write_flag(FlagField::Card);
    let malformed = move || batches.with(|set| set.get(id).is_some_and(|group| group.malformed));
    // Control keys, not steps.
    let menu = Memo::new(move |_| {
        batches.with(|set| {
            set.get(id).map_or_else(Vec::new, |group| {
                menu_settings(&group.fields.controls)
                    .into_iter()
                    .map(|setting| setting.key)
                    .filter(|key| {
                        !group
                            .unmapped
                            .iter()
                            .any(|raw| raw.as_str() == key.as_str())
                    })
                    .collect::<Vec<_>>()
            })
        })
    });
    let schema_controls = Memo::new(move |_| {
        let (body, firmware) = batches.with(|set| {
            set.get(id)
                .map(|group| (group.fields.body.clone(), group.fields.firmware.clone()))
                .unwrap_or_default()
        });
        catalog.with(|catalog| {
            let catalog = catalog.as_ref()?;
            let schema = catalog
                .schemas
                .iter()
                .find(|schema| schema.body.as_str() == body)?;
            let epoch = schema
                .resolve_firmware(&firmware)
                .map(|resolved| resolved.epoch)
                .or_else(|| schema.epochs.first())?;
            Some(epoch.controls.clone())
        })
    });
    let raws = snapshot.raws.join(", ");
    let family =
        Memo::new(move |_| batches.with(|set| set.get(id).and_then(|group| group.family.clone())));
    let mono_filter =
        Memo::new(move |_| batches.with(|set| set.get(id).and_then(|group| group.mono_filter)));
    let blocked =
        Memo::new(move |_| batches.with(|set| set.get(id).and_then(|group| group.blocked.clone())));
    let camera_ready =
        move || batches.with(|set| set.get(id).is_some_and(|group| group.camera_ready));
    let unavailable = Memo::new(move |_| {
        batches.with(|set| {
            set.get(id)
                .map(|group| group.unavailable.clone())
                .unwrap_or_default()
        })
    });
    let unmapped =
        Memo::new(move |_| batches.with(|set| set.get(id).map_or_else(Vec::new, setting_rows)));
    let notes = Memo::new(move |_| {
        batches.with(|set| {
            set.get(id)
                .map(|group| group.notes.clone())
                .unwrap_or_default()
        })
    });
    let renders = snapshot
        .renders
        .iter()
        .map(RenderFile::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let body_id = format!("body-id{suffix}");
    let firmware_id = format!("firmware{suffix}");
    let sim_id = format!("sim{suffix}");
    let target_id = format!("recipe-target{suffix}");
    let card_id = format!("card-firmware-id{suffix}");
    let card_list_id = format!("card-firmware-ids{suffix}");
    let card_version_id = format!("card-firmware-version{suffix}");
    let controls_id = format!("controls{suffix}");

    let unmapped_body = move || {
        batches.with(|set| {
            catalog.with(|catalog| {
                set.get(id)
                    .and_then(|group| {
                        catalog
                            .as_ref()
                            .and_then(|catalog| catalog.schema_for(group))
                    })
                    .is_some_and(looklab_schema::ControlSchema::needs_mapping)
            })
        })
    };
    view! {
        <div class="batch-editor">
            <p class="muted">{raws}</p>
            <p class="muted">{renders}</p>
            {move || batches.with(|set| set.get(id).and_then(|group| group.dr_priority)).map(|e| view! {
                <p role="status">"DR-P recorded; not yet used in fitting or matching."</p>
                <p>{format!("Maker-note evidence: selector 0x1443 = {:?}, auto-named strength 0x1444 = {:?}, fixed-named strength 0x1445 = {:?}. Strength interpretation unresolved.", e.selector, e.auto_strength, e.fixed_strength)}</p>
                <p>"Samples and evidence may be retained for up to 180 days to investigate this mode. No camera serial will be linked."</p>
            })}
            <label for=body_id.clone()>"Camera"</label>
            <input id=body_id type="text" prop:value=body
                on:input=move |event| write_body(event_target_value(&event))
                on:change=move |event| revalidate_body(event_target_value(&event))/>
            <label for=firmware_id.clone()>"Firmware"</label>
            <input id=firmware_id type="text" prop:value=firmware disabled=unmapped_body
                on:input=move |event| write_firmware(event_target_value(&event))/>
            {move || unmapped_body().then(|| view! { <p role="status">{WAITING_MAPPING}</p> })}
            <div hidden=unmapped_body>
            <label for=sim_id.clone()>"Film simulation"</label>
            <input id=sim_id type="text" prop:value=sim
                on:input=move |event| write_sim(event_target_value(&event))/>
            {move || family.get().map(|family| view! {
                <p class="muted">{format!("Normalized family: {family}")}</p>
            })}
            {move || mono_filter.get().map(|filter| view! {
                <p class="muted">{format!("Normalized monochrome filter: {filter:?}")}</p>
            })}
            </div>
            <label>
                <input type="checkbox" prop:checked=recipe
                    on:change=move |event| write_recipe(event_target_checked(&event))/>
                " Settings contribution"
            </label>
            <div hidden=move || !recipe()>
                <label for=target_id.clone()>"Look these settings are trying to match"</label>
                <input id=target_id type="text" prop:value=target
                    on:input=move |event| write_target(event_target_value(&event))/>
            </div>
            <label>
                <input type="checkbox" prop:checked=card
                    on:change=move |event| write_card(event_target_checked(&event))/>
                " Rendered by custom firmware"
            </label>
            <div hidden=move || !card()>
                <p class="muted">
                    "The JPEG's custom-firmware label fills this in when available. Otherwise, enter the firmware you used."
                </p>
                <label for=card_id.clone()>"Custom firmware name"</label>
                <input id=card_id type="text" list=card_list_id.clone() prop:value=card_firmware_id
                    on:input=move |event| write_card_id(event_target_value(&event))/>
                <datalist id=card_list_id>
                    {firmware_ids.into_iter().map(|id| view! { <option value=id></option> }).collect_view()}
                </datalist>
                <label for=card_version_id.clone()>"Custom firmware version"</label>
                <input id=card_version_id type="text" prop:value=card_firmware_version
                    on:input=move |event| write_card_version(event_target_value(&event))/>
            </div>
            {move || malformed().then(|| view! {
                <p class="warn" role="alert">
                    "Some photos have an unreadable custom-firmware label. Choose custom firmware and enter its name and version, or remove those files."
                </p>
            })}
            <div hidden=unmapped_body>
            <h3>"Camera settings"</h3>
            {move || menu.get().into_iter().map(|key| {
                let control = schema_controls.get().and_then(|controls| {
                    controls
                        .into_iter()
                        .find(|control| control.key.as_str() == key.as_str())
                });
                let label = control_label(key.as_str());
                let field_id = unmapped_field_id(id, key.as_str());
                control_input(batches, id, key, control, Some(field_id), label, false)
            }).collect_view()}
            {move || {
                let rows = unmapped.get();
                (!rows.is_empty()).then(|| view! {
                <p class="warn" role="alert">
                    "These settings need a value before this batch can be sent. Enter the value you used for each one."
                </p>
                <div class="unmapped-controls">
                    {rows.into_iter().filter_map(|raw| looklab_schema::ControlKey::new(&raw).ok()).map(|key| {
                        let control = schema_controls.get().and_then(|controls| {
                            controls
                                .into_iter()
                                .find(|control| control.key.as_str() == key.as_str())
                        });
                        let label = control_label(key.as_str());
                        let field_id = unmapped_field_id(id, key.as_str());
                        control_input(batches, id, key, control, Some(field_id), label, true)
                    }).collect_view()}
                </div>
                })
            }}
            <Disclosure summary="Setting sources".to_owned()>
                <ul class="setting-sources">
                    {move || {
                        let text = source_controls();
                        menu_settings(&text).into_iter().map(|setting| {
                            let key = setting.key.as_str().to_owned();
                            let step = setting.step;
                            let reproduced = batches.with(|set| {
                                set.get(id).is_some_and(|group| {
                                    group
                                        .reproduced
                                        .iter()
                                        .any(|(known, known_step)| known == &key && *known_step == step)
                                })
                            });
                            view! {
                                <li>{format!("{key} = {step}: {}", if reproduced { "reproduced from the photo" } else { "declared" })}</li>
                            }
                        }).collect_view()
                    }}
                </ul>
            </Disclosure>
            <Disclosure summary="Technical settings editor".to_owned()>
            <label for=controls_id.clone()>"Settings (key=step, one per line)"</label>
            <textarea id=controls_id rows="3" prop:value=controls
                on:input=move |event| write_controls(event_target_value(&event))></textarea>
            </Disclosure>
            </div>
            {move || blocked.get().map(|reason| view! {
                <p class="warn" role="alert">{reason}</p>
            })}
            <Show when=move || !camera_ready()>
                <button type="button" on:click=move |_| {
                    let current = batches.with_untracked(|set| {
                        set.get(id).map(|group| group.fields.body.clone()).unwrap_or_default()
                    });
                    revalidate_body(current);
                }>"Check camera again"</button>
            </Show>
            {move || {
                let unavailable = unavailable.get();
                (!unavailable.is_empty()).then(|| view! {
                    <p class="muted" role="status">
                        "Please check these settings, which could not be read: " {unavailable.join("; ")}
                    </p>
                })
            }}
            {move || {
                let notes = notes.get();
                (!notes.is_empty()).then(|| view! {
                    <ul class="muted">
                        {notes.into_iter().map(|note| view! { <li>{note}</li> }).collect_view()}
                    </ul>
                })
            }}
        </div>
    }
}

#[derive(Clone)]
struct GroupCatalog {
    index: looklab_publish::SiteIndex,
    schemas: Vec<looklab_schema::ControlSchema>,
}

impl GroupCatalog {
    fn schema_for(&self, group: &ContributionGroup) -> Option<&looklab_schema::ControlSchema> {
        self.schemas
            .iter()
            .find(|schema| schema.body.as_str() == group.fields.body)
    }

    fn put_schema(&mut self, schema: looklab_schema::ControlSchema) {
        if let Some(existing) = self
            .schemas
            .iter_mut()
            .find(|existing| existing.body == schema.body)
        {
            *existing = schema;
        } else {
            self.schemas.push(schema);
        }
    }
}

fn matching_camera<'a>(
    fact: &looklab_wasm::pairing::FileFacts,
    index: &'a looklab_publish::SiteIndex,
) -> Option<&'a looklab_publish::BodySummary> {
    let identity =
        looklab_prep::CameraIdentity::new(fact.make.as_deref()?, fact.model.as_deref()?)?;
    index
        .bodies
        .iter()
        .find(|camera| identity.matches(&camera.make, &camera.model))
}

/// The cameras whose schemas the catalog needs: those named by the files and
/// any body a restored draft chose by hand.
fn bodies_to_load(
    facts: &[looklab_wasm::pairing::FileFacts],
    index: &looklab_publish::SiteIndex,
    batches: &BatchSet,
) -> Vec<looklab_schema::BodyId> {
    let mut bodies = Vec::new();
    for camera in &index.bodies {
        if facts
            .iter()
            .any(|fact| matching_camera(fact, index).is_some_and(|matched| matched.id == camera.id))
            && !bodies.contains(&camera.id)
        {
            bodies.push(camera.id.clone());
        }
    }
    for group in batches.groups() {
        if let Ok(id) = looklab_schema::BodyId::new(&group.fields.body)
            && !bodies.contains(&id)
        {
            bodies.push(id);
        }
    }
    bodies
}

fn title_case_words(value: &str) -> String {
    value
        .split(['-', '_'])
        .flat_map(str::split_whitespace)
        .map(|word| {
            let mut chars = word.chars();
            let Some(first) = chars.next() else {
                return String::new();
            };
            first
                .to_uppercase()
                .chain(chars.flat_map(char::to_lowercase))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn camera_display(
    fact: Option<&looklab_wasm::pairing::FileFacts>,
    catalog: Option<&GroupCatalog>,
) -> String {
    let Some(fact) = fact else {
        return "Camera not read".to_owned();
    };
    if let Some(camera) = catalog.and_then(|catalog| matching_camera(fact, &catalog.index)) {
        return format!("{} {}", camera.make, camera.model);
    }
    let make = fact
        .make
        .as_deref()
        .map(title_case_words)
        .unwrap_or_else(|| "Unknown".to_owned());
    let model = fact
        .model
        .as_deref()
        .unwrap_or("camera")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    format!("{make} {model}")
}

fn sim_menu_label(
    key: &looklab_schema::SimKey,
    fact: Option<&looklab_wasm::pairing::FileFacts>,
    catalog: Option<&GroupCatalog>,
) -> String {
    let label = (|| {
        let catalog = catalog?;
        let fact = fact?;
        let camera = matching_camera(fact, &catalog.index)?;
        let schema = catalog
            .schemas
            .iter()
            .find(|schema| schema.body == camera.id)?;
        let epoch = fact
            .firmware
            .as_deref()
            .and_then(|firmware| schema.resolve_firmware(firmware))
            .map(|resolved| resolved.epoch)
            .or_else(|| schema.epochs.first())?;
        let sim = epoch.native_sims.iter().find(|sim| sim.key == *key)?;
        catalog
            .index
            .looks
            .iter()
            .find(|look| look.slug.as_str() == sim.look.as_str())
            .map(|look| look.name.clone())
    })();
    label.unwrap_or_else(|| title_case_words(key.as_str()))
}

#[component]
fn Pairing(
    plan: PairingPlan,
    batches: RwSignal<BatchSet>,
    catalog: RwSignal<Option<GroupCatalog>>,
) -> impl IntoView {
    let PairingPlan {
        groups,
        unpaired,
        facts,
    } = plan;
    let pair_count = groups.len();
    let render_count = groups.iter().map(|group| group.jpegs.len()).sum::<usize>();
    let show_pairs = pair_count <= 3 && render_count <= 8;
    let unpaired_count = unpaired.len();
    view! {
        <div class="pairing">
            <h3>{format!("{pair_count} {} found", if pair_count == 1 { "pair" } else { "pairs" })}</h3>
            <details class="paired-files" open=show_pairs>
                <summary>{format!("{pair_count} paired {} · {render_count} {}", if pair_count == 1 { "RAW" } else { "RAWs" }, if render_count == 1 { "JPEG" } else { "JPEGs" })}</summary>
            <div class="pairing-cards">
                {groups.into_iter().map(|group| {
                    let fact = facts.iter().find(|fact| fact.name == group.raw).cloned();
                    let camera_fact = fact.clone();
                    let look_fact = fact.clone();
                    let raw = group.raw.clone();
                    view! {
                    <article class="pairing-card">
                        <h4>{move || catalog.with(|catalog| camera_display(camera_fact.as_ref(), catalog.as_ref()))}</h4>
                        <p class="help-meta">{move || {
                            let names = batches.with(|set| {
                                set.groups().iter()
                                    .filter(|batch| batch.raws.contains(&raw))
                                    .filter(|batch| !batch.fields.sim.is_empty())
                                    .map(|batch| {
                                        looklab_schema::SimKey::new(&batch.fields.sim)
                                            .map(|key| catalog.with(|catalog| sim_menu_label(&key, look_fact.as_ref(), catalog.as_ref())))
                                            .unwrap_or_else(|_| title_case_words(&batch.fields.sim))
                                    })
                                    .collect::<BTreeSet<_>>()
                            });
                            if names.is_empty() {
                                "No built-in look identified".to_owned()
                            } else {
                                format!("Built-in looks: {}", names.into_iter().collect::<Vec<_>>().join(", "))
                            }
                        }}</p>
                        <p><strong>{group.raw}</strong></p>
                        <p>{format!("{} paired {}", group.jpegs.len(), if group.jpegs.len() == 1 { "JPEG" } else { "JPEGs" })}</p>
                        <p class="muted">{group.jpegs.join(", ")}</p>
                    </article>
                }}).collect_view()}
            </div>
            </details>
            {(!unpaired.is_empty()).then(|| view! {
                <details>
                    <summary>{format!("{unpaired_count} unpaired file(s)")}</summary>
                    <ul>
                        {unpaired.into_iter().map(|entry| view! {
                            <li>{entry.name} ": " {match entry.reason {
                                looklab_wasm::pairing::UnpairedReasonView::UnsupportedFileKind => "Not a supported RAW or JPEG file.".to_owned(),
                                looklab_wasm::pairing::UnpairedReasonView::NoCounterpart => "No matching RAW or JPEG was found.".to_owned(),
                                looklab_wasm::pairing::UnpairedReasonView::BodyMismatch => "The matching file was taken with a different camera.".to_owned(),
                                looklab_wasm::pairing::UnpairedReasonView::AmbiguousCounterpart => "More than one file could be its match. Add one pair at a time.".to_owned(),
                                looklab_wasm::pairing::UnpairedReasonView::SeparateShot => "This JPEG is from a different shot than the RAW with the same name.".to_owned(),
                                looklab_wasm::pairing::UnpairedReasonView::Unreadable(_) => "The file could not be read. Try the original camera file.".to_owned(),
                            }}</li>
                        }).collect_view()}
                    </ul>
                </details>
            })}
        </div>
    }
}

#[component]
fn CoverageMapView(map: CoverageMap) -> impl IntoView {
    let canvas = NodeRef::<Canvas>::new();
    let bins = map.bins;
    let counts = map.counts.clone();
    let max = map.max;
    Effect::new(move |_| {
        let Some(canvas) = canvas.get() else {
            return;
        };
        let Ok(canvas) = canvas.dyn_into::<HtmlCanvasElement>() else {
            return;
        };
        canvas.set_width(bins * 6);
        canvas.set_height(bins * 6);
        let Some(context) = context(&canvas) else {
            return;
        };
        for y in 0..bins {
            for x in 0..bins {
                let count = counts[(y * bins + x) as usize];
                let level = if max == 0 {
                    0.0
                } else {
                    f64::from(count) / f64::from(max)
                };
                let value = (40.0 + level * 180.0) as u8;
                context.set_fill_style_str(&format!("rgb({value}, {value}, {value})"));
                context.fill_rect(f64::from(x * 6), f64::from(y * 6), 6.0, 6.0);
            }
        }
    });
    view! {
        <figure class="plot">
            <canvas node_ref=canvas role="img" aria-label="Coverage of processed samples"></canvas>
            <figcaption>{format!("What your renders add: {} samples from {} {}. Brighter areas contain more samples.", map.samples, map.images, if map.images == 1 { "render" } else { "renders" })}</figcaption>
        </figure>
    }
}

#[component]
fn ColourCloud(points: RwSignal<Vec<[f32; 3]>>) -> impl IntoView {
    let canvas = NodeRef::<Canvas>::new();
    Effect::new(move |_| {
        points.with(|points| draw_points(&canvas, points, Projection::Cloud));
    });
    view! {
        <figure class="plot">
            <canvas node_ref=canvas role="img" aria-label="3D colour cloud of the samples that leave"></canvas>
            <figcaption>"Output samples (downsampled for large selections)"</figcaption>
        </figure>
    }
}

#[component]
fn SamplesImage(points: RwSignal<Vec<[f32; 3]>>) -> impl IntoView {
    let canvas = NodeRef::<Canvas>::new();
    Effect::new(move |_| {
        points.with(|points| draw_points(&canvas, points, Projection::Image));
    });
    view! {
        <figure class="plot">
            <canvas node_ref=canvas role="img" aria-label="Samples laid out as an image in upload order"></canvas>
            <figcaption>"Can you see the photo? Displayed samples in upload order look like noise."</figcaption>
        </figure>
    }
}

/// Keep the exact sample count and histogram, without retaining an unbounded
/// array of display points or decoding all sample blobs at once.
async fn inspect_processed(groups: &[ProcessedGroup]) -> (Option<CoverageMap>, Vec<[f32; 3]>) {
    const DISPLAY_POINT_LIMIT: usize = 32_768;
    let mut inspector = SampleInspector::new(DISPLAY_POINT_LIMIT);
    for blob in groups.iter().flat_map(|group| &group.blobs) {
        let Ok(bytes) = blob.bytes().await else {
            return (None, Vec::new());
        };
        if inspector.add_blob(&bytes).is_err() {
            return (None, Vec::new());
        }
    }
    let (map, points) = inspector.finish();
    (Some(map), points)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Projection {
    Cloud,
    Image,
}

fn draw_points(node: &NodeRef<Canvas>, points: &[[f32; 3]], projection: Projection) {
    let Some(canvas) = node.get() else {
        return;
    };
    let Ok(canvas) = canvas.dyn_into::<HtmlCanvasElement>() else {
        return;
    };
    let side = ((points.len() as f64).sqrt().ceil() as u32).max(1);
    let (width, height) = match projection {
        Projection::Cloud => (320, 240),
        Projection::Image => (side, side),
    };
    canvas.set_width(width);
    canvas.set_height(height);
    let Some(context) = context(&canvas) else {
        return;
    };
    context.set_fill_style_str("#101010");
    context.fill_rect(0.0, 0.0, f64::from(width), f64::from(height));
    if projection == Projection::Image {
        let pixel = 1;
        for (index, rgb) in points.iter().enumerate() {
            let x = (index as u32 % side) * pixel;
            let y = (index as u32 / side) * pixel;
            context.set_fill_style_str(&colour(*rgb));
            context.fill_rect(
                f64::from(x),
                f64::from(y),
                f64::from(pixel),
                f64::from(pixel),
            );
        }
        return;
    }
    for rgb in points {
        let x = 0.5 + f64::from(rgb[0] - rgb[2]) * 0.45;
        let y = 0.7 + f64::from(rgb[0] + rgb[2]) * 0.15 - f64::from(rgb[1]) * 0.6;
        let px = x * f64::from(width);
        let py = y * f64::from(height);
        context.set_fill_style_str(&colour(*rgb));
        context.fill_rect(px, py, 1.5, 1.5);
    }
}

fn colour(rgb: [f32; 3]) -> String {
    let channel = |value: f32| -> u8 { (value.clamp(0.0, 1.0) * 255.0).round() as u8 };
    format!(
        "rgb({}, {}, {})",
        channel(rgb[0]),
        channel(rgb[1]),
        channel(rgb[2])
    )
}

fn context(canvas: &HtmlCanvasElement) -> Option<CanvasRenderingContext2d> {
    canvas
        .get_context("2d")
        .ok()
        .flatten()?
        .dyn_into::<CanvasRenderingContext2d>()
        .ok()
}

fn metadata_rows(image: &PrepSummary) -> Vec<(String, String)> {
    let value = serde_json::to_value(&image.metadata).unwrap_or(serde_json::Value::Null);
    let Some(object) = value.as_object() else {
        return Vec::new();
    };
    let mut rows: Vec<_> = object
        .iter()
        .filter(|(_, value)| !value.is_null())
        .map(|(key, value)| (key.clone(), value.to_string()))
        .collect();
    if let Some(evidence) = image.dr_priority {
        rows.push((
            "dr_priority".to_owned(),
            serde_json::to_string(&evidence).unwrap_or_default(),
        ));
    }
    rows
}

struct SiteBody {
    body: String,
    yaml: String,
    schema: looklab_schema::ControlSchema,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SiteBodyError {
    Transient(String),
    Unavailable(String),
}

impl SiteBodyError {
    fn message(&self) -> &str {
        match self {
            Self::Transient(message) | Self::Unavailable(message) => message,
        }
    }

    fn blocks(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

fn apply_site_error(reading: &mut PairReading, error: &SiteBodyError) {
    reading.ready = false;
    reading.note = Some(error.message().to_owned());
    if error.blocks() {
        reading.blocked = Some(error.message().to_owned());
    }
}

/// Reads each pair's settings from its makernotes, keeping only the latest answer per file and drop.
async fn read_pairs(
    pairing: &PairingPlan,
    files: &[LocalFile],
    parsed: &[(String, ParsedMetadata)],
    ledger: StoredValue<PrefillLedger, leptos::prelude::LocalStorage>,
    epoch: u64,
) -> Vec<PairReading> {
    let mut bodies: HashMap<(String, String), Result<SiteBody, SiteBodyError>> = HashMap::new();
    let mut readings = Vec::new();
    let mut visited = 0;
    for pair in &pairing.groups {
        for name in &pair.jpegs {
            if visited % 8 == 0 {
                let _ = wasm_bindgen_futures::JsFuture::from(crate::ui::yield_browser()).await;
            }
            visited += 1;
            let Some(render) = RenderFile::new(name) else {
                continue;
            };
            let Some(ticket) =
                ledger.try_update_value(|ledger| ledger.begin(epoch, render.as_str()))
            else {
                return readings;
            };
            let reading =
                reading_for_render(pairing, pair, &render, files, parsed, &mut bodies).await;
            if ledger.with_value(|ledger| ledger.accept(&ticket)) {
                readings.push(reading);
            }
        }
    }
    readings
}

async fn reading_for_render(
    pairing: &PairingPlan,
    pair: &looklab_wasm::PairGroup,
    render: &RenderFile,
    files: &[LocalFile],
    parsed: &[(String, ParsedMetadata)],
    bodies: &mut HashMap<(String, String), Result<SiteBody, SiteBodyError>>,
) -> PairReading {
    let facts = [pair.raw.as_str(), render.as_str()]
        .into_iter()
        .filter_map(|name| pairing.facts.iter().find(|fact| fact.name == name))
        .collect::<Vec<_>>();
    let exclusion = renderer_for(pairing, pair, render.as_str())
        .and_then(|renderer| renderer_exclusion(render.as_str(), renderer));
    let mut reading = PairReading {
        raw: pair.raw.clone(),
        render: render.clone(),
        camera: facts.first().map(|fact| CameraKey {
            make: fact.make.clone(),
            model: fact.model.clone(),
        }),
        body: String::new(),
        epoch: None,
        firmware: facts
            .iter()
            .find(|fact| fact.name == render.as_str())
            .and_then(|fact| fact.firmware.clone())
            .or_else(|| facts.first().and_then(|fact| fact.firmware.clone()))
            .unwrap_or_default(),
        sim: None,
        controls: Vec::new(),
        unavailable: Vec::new(),
        unmapped: Vec::new(),
        card: facts
            .iter()
            .find(|fact| fact.name == render.as_str())
            .and_then(|fact| fact.render_tag.clone()),
        malformed: facts
            .iter()
            .any(|fact| fact.name == render.as_str() && fact.render_tag_malformed),
        ready: false,
        blocked: None,
        render_class: RenderClass::Colour,
        family: None,
        mono_filter: None,
        monochrome: Vec::new(),
        note: None,
        exclusion,
        dr_priority: parsed
            .iter()
            .find(|(name, _)| name == render.as_str())
            .and_then(|(_, metadata)| metadata.fuji.as_ref())
            .and_then(|fuji| fuji.look.dr_priority),
    };
    if reading.exclusion.is_some() {
        return reading;
    }
    let Some((make, model)) = reading
        .camera
        .as_ref()
        .and_then(|camera| Some((camera.make.clone()?, camera.model.clone()?)))
    else {
        reading.note = Some("the files do not name a camera".to_owned());
        return reading;
    };
    if find_file(files, &pair.raw).is_none() {
        reading.note = Some("the RAW is no longer available".to_owned());
        return reading;
    }
    let key = (make.trim().to_lowercase(), model.trim().to_lowercase());
    if !bodies.contains_key(&key) {
        bodies.insert(key.clone(), site_body(&make, &model).await);
    }
    let site = match bodies.get(&key) {
        Some(Ok(site)) => site,
        Some(Err(error)) => {
            apply_site_error(&mut reading, error);
            return reading;
        }
        None => return reading,
    };
    reading.body = site.body.clone();
    reading.ready = true;
    if site.schema.needs_mapping() {
        reading.note = Some(WAITING_MAPPING.to_owned());
        if parsed
            .iter()
            .find(|(name, _)| name == render.as_str())
            .and_then(|(_, metadata)| metadata.fuji.as_ref())
            .and_then(|metadata| metadata.look.saturation.as_ref())
            .is_some_and(|tag| {
                matches!(
                    tag.value,
                    Some(
                        looklab_meta::ColorSaturation::Monochrome(_)
                            | looklab_meta::ColorSaturation::Acros(_)
                    )
                )
            })
        {
            reading.render_class = RenderClass::Monochrome;
            reading.monochrome.push(looklab_wasm::MonochromeRender {
                file: render.as_str().to_owned(),
                sim: "B&W".to_owned(),
            });
        }
        return reading;
    }
    if find_file(files, render.as_str()).is_none() {
        reading.note = Some("the JPEG is no longer available".to_owned());
        return reading;
    }
    let pair_files = [pair.raw.as_str(), render.as_str()]
        .into_iter()
        .filter_map(|name| {
            parsed
                .iter()
                .find(|(known, _)| known.as_str() == name)
                .map(|(known, metadata)| (known.as_str(), metadata))
        })
        .collect::<Vec<_>>();
    match prefill_settings_parsed(&site.yaml, &pair_files) {
        Ok(prefill) => {
            let resolved = site.schema.resolve_firmware(&prefill.firmware);
            let epoch = resolved.map(|resolved| resolved.epoch);
            if let Some(resolved) = resolved
                && resolved.is_provisional()
            {
                let epoch = resolved.epoch;
                reading.note = Some(format!(
                    "Firmware {} is outside the range we have recorded ({} to {}). Your photos are used with epoch {}, and a range update is reviewed after you send.",
                    prefill.firmware, epoch.firmware.from, epoch.firmware.to, epoch.id
                ));
            }
            reading.epoch = epoch.map(|epoch| epoch.id);
            reading.firmware = prefill.firmware;
            reading.sim = prefill.sim;
            reading.controls = prefill.controls;
            reading.unavailable = prefill.unavailable;
            reading.unmapped = prefill.unmapped;
            reading.dr_priority = prefill.dr_priority.or(reading.dr_priority);
            reading.family = prefill.family;
            reading.mono_filter = prefill.mono_filter;
            reading.monochrome = prefill.monochrome;
            reading.render_class = match prefill.render_class {
                Some(looklab_schema::RenderClass::Monochrome) => RenderClass::Monochrome,
                _ => RenderClass::Colour,
            };
            if let Some(tag) = &reading.card
                && let Some(epoch) = epoch
                && let Ok(family) = looklab_schema::LookId::new(tag.look_slug.as_str())
                && let Some(declared) = epoch.family_render_class(&family)
                && let Some(fuji) = parsed
                    .iter()
                    .find(|(name, _)| name.as_str() == render.as_str())
                    .and_then(|(_, metadata)| metadata.fuji.as_ref())
            {
                let values = looklab_schema::MakernoteValues::from(&fuji.look);
                if let Ok(classified) =
                    looklab_schema::classify_card_render(epoch, &family, declared, &values)
                {
                    reading.mono_filter = classified.mono_filter;
                    reading.render_class = match classified.render_class {
                        looklab_schema::RenderClass::Monochrome => RenderClass::Monochrome,
                        looklab_schema::RenderClass::Colour => RenderClass::Colour,
                    };
                    let (settings, problems) = looklab_schema::settings_from_makernote_for(
                        &site.schema,
                        epoch.id,
                        &classified.family,
                        &values,
                    );
                    reading.controls = settings
                        .entries()
                        .iter()
                        .map(|setting| (setting.key.to_string(), setting.step))
                        .collect();
                    let reach = looklab_schema::applicable_controls(epoch, &classified.family);
                    reading.family = Some(classified.family);
                    let reproduced = reading
                        .controls
                        .iter()
                        .map(|(key, _)| key.as_str())
                        .collect::<Vec<_>>();
                    let mut unmapped = reach
                        .mapped
                        .iter()
                        .chain(&reach.unmapped)
                        .filter(|key| !reproduced.contains(&key.as_str()))
                        .map(ToString::to_string)
                        .collect::<Vec<_>>();
                    if reading.render_class == RenderClass::Monochrome {
                        for key in &reach.spatial {
                            if !reproduced.contains(&key.as_str())
                                && !unmapped.iter().any(|known| known.as_str() == key.as_str())
                            {
                                unmapped.push(key.to_string());
                            }
                        }
                    }
                    reading.unmapped = unmapped;
                    reading.unavailable = problems.iter().map(ToString::to_string).collect();
                    let sim = reading.sim.clone().unwrap_or_default();
                    if reading.render_class == RenderClass::Monochrome {
                        if !reading
                            .monochrome
                            .iter()
                            .any(|known| known.file == render.as_str())
                        {
                            reading.monochrome.push(looklab_wasm::MonochromeRender {
                                file: render.as_str().to_owned(),
                                sim,
                            });
                        }
                    } else {
                        reading
                            .monochrome
                            .retain(|known| known.file != render.as_str());
                    }
                }
            }
        }
        Err(error) => reading.note = Some(error.to_string()),
    }
    if reading.dr_priority.is_some() {
        reading.controls.retain(|(key, _)| !priority_disabled(key));
        reading.unmapped.retain(|key| !priority_disabled(key));
    }
    reading
}

async fn site_body(make: &str, model: &str) -> Result<SiteBody, SiteBodyError> {
    let index = data::index().await.map_err(SiteBodyError::Transient)?;
    site_body_from_index(&index, make, model).await
}

async fn site_body_from_index(
    index: &looklab_publish::SiteIndex,
    make: &str,
    model: &str,
) -> Result<SiteBody, SiteBodyError> {
    let unavailable = || {
        SiteBodyError::Unavailable(format!(
            "Camera settings are not available for {make} {model}."
        ))
    };
    let yaml = match camera_schema_source(index, make, model)
        .or_else(|| {
            looklab_meta::make_has_look_fields(Some(make))
                .then(|| looklab_schema::body_id_from_name(make, model).ok())
                .flatten()
                .map(CameraSchemaSource::Uncatalogued)
        })
        .ok_or_else(unavailable)?
    {
        CameraSchemaSource::Published(id) => {
            data::body(id.make(), id.model())
                .await
                .map_err(SiteBodyError::Transient)?
                .schema
        }
        CameraSchemaSource::Draft(id) => data::contribution_body_draft(id)
            .await
            .map_err(SiteBodyError::Transient)?
            .ok_or_else(unavailable)?,
        CameraSchemaSource::Uncatalogued(id) => data::contribution_body_draft(&id)
            .await
            .map_err(SiteBodyError::Transient)?
            .ok_or_else(unavailable)?,
    };
    site_body_from_yaml(yaml)
}

enum CameraSchemaSource<'a> {
    Published(&'a looklab_schema::BodyId),
    Draft(&'a looklab_schema::BodyId),
    Uncatalogued(looklab_schema::BodyId),
}

fn camera_schema_source<'a>(
    index: &'a looklab_publish::SiteIndex,
    make: &str,
    model: &str,
) -> Option<CameraSchemaSource<'a>> {
    let id = looklab_schema::BodyId::new(&format!("{make}/{model}")).ok();
    let identity = looklab_prep::CameraIdentity::new(make, model);
    let matches = |candidate: &looklab_schema::BodyId, known_make: &str, known_model: &str| {
        id.as_ref() == Some(candidate)
            || identity
                .as_ref()
                .is_some_and(|identity| identity.matches(known_make, known_model))
    };
    if let Some(body) = index
        .bodies
        .iter()
        .find(|body| matches(&body.id, &body.make, &body.model))
    {
        return Some(CameraSchemaSource::Published(&body.id));
    }
    index
        .manuals
        .iter()
        .find(|camera| matches(&camera.id, &camera.make, &camera.model))
        .map(|camera| CameraSchemaSource::Draft(&camera.id))
}

const WAITING_MAPPING: &str = "No camera settings mapping is available yet. You can send these photos, but they won't be checked or used until a mapping is available.";

fn site_body_from_yaml(yaml: String) -> Result<SiteBody, SiteBodyError> {
    let schema = looklab_schema::validate_control_schema(&yaml).map_err(|errors| {
        SiteBodyError::Unavailable(
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "),
        )
    })?;
    Ok(SiteBody {
        body: schema.body.to_string(),
        yaml,
        schema,
    })
}

fn apply_site_prefill(
    group: &mut ContributionGroup,
    body: &str,
    prefill: looklab_wasm::SettingsPrefill,
) {
    group.fields.body = body.to_owned();
    group.fields.firmware = prefill.firmware;
    group.fields.sim = prefill.sim.unwrap_or_default();
    group.fields.controls = prefill
        .controls
        .iter()
        .map(|(key, step)| format!("{key}={step}"))
        .collect::<Vec<_>>()
        .join("\n");
    group.reproduced = prefill.controls;
    group.unavailable = prefill.unavailable;
    group.unmapped = prefill.unmapped;
    group.family = prefill.family;
    group.mono_filter = prefill.mono_filter;
    group.monochrome = prefill.monochrome;
    group.dr_priority = prefill.dr_priority;
    if group.dr_priority.is_some() {
        group.reproduced.retain(|(key, _)| !priority_disabled(key));
        group.unmapped.retain(|key| !priority_disabled(key));
        group.fields.controls = group
            .reproduced
            .iter()
            .map(|(key, step)| format!("{key}={step}"))
            .collect::<Vec<_>>()
            .join("\n");
        group.serial_opt_in = false;
    }
    group.blocked = None;
    group.camera_ready = true;
    group.notes.clear();
}

struct DraftGroup<'a> {
    body: &'a str,
    firmware: &'a str,
    sim: &'a str,
    controls: &'a str,
    schema: Option<&'a looklab_schema::ControlSchema>,
    reproduced: &'a [(String, i64)],
    unmapped: &'a [String],
    snapshot_version: u64,
    recipe: bool,
    target: &'a str,
    card: bool,
    tag: Option<&'a RenderTag>,
    malformed: bool,
    blocked: Option<&'a str>,
    card_firmware_id: &'a str,
    card_firmware_version: &'a str,
    monochrome: bool,
    monochrome_opt_in: bool,
    dr_priority: Option<DrPriorityEvidence>,
}

fn group_settings(draft: DraftGroup<'_>) -> Result<GroupSettings, String> {
    if let Some(reason) = draft.blocked {
        return Err(reason.to_owned());
    }
    let render_class = if draft.monochrome {
        RenderClass::Monochrome
    } else {
        RenderClass::Colour
    };
    if draft.monochrome && !draft.monochrome_opt_in {
        return Err(
            "Select monochrome model development to send this batch's B&W renders.".to_owned(),
        );
    }
    let monochrome_authorization = (render_class == RenderClass::Monochrome)
        .then_some(MonochromeAuthorization::ModelDevelopment180Days);
    let unmapped = draft
        .schema
        .is_some_and(looklab_schema::ControlSchema::needs_mapping);
    let validation = if unmapped {
        ControlValidation::default()
    } else {
        validate_controls(
            draft.controls,
            draft.unmapped,
            draft.reproduced,
            draft.schema,
            draft.firmware,
        )
    };
    let validation = reject_priority_controls(validation, draft.dr_priority);
    if validation.blocked() {
        let mut parts = Vec::new();
        if !validation.fields.is_empty() {
            let fields = validation
                .fields
                .into_iter()
                .map(|field| {
                    if field.choices.is_empty() {
                        field.key
                    } else {
                        format!("{} ({})", field.key, field.choices)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("still needs a valid value for {fields}"));
        }
        if !validation.problems.is_empty() {
            parts.push(format!(
                "has invalid settings: {}",
                validation.problems.join("; ")
            ));
        }
        return Err(format!(
            "This batch {}. Enter the value you used under Camera settings, or remove those photos from the batch.",
            parts.join(" and ")
        ));
    }
    let mut entries = Vec::new();
    for setting in validation.entries {
        let source = if draft
            .reproduced
            .iter()
            .any(|(reproduced, reproduced_step)| {
                reproduced == setting.key.as_str() && *reproduced_step == setting.step
            }) {
            SettingSource::Reproduced
        } else {
            SettingSource::Declared
        };
        entries.push(ControlSetting {
            key: setting.key.to_string(),
            step: setting.step,
            source,
        });
    }
    let intent = if let Some(tag) = draft.tag {
        IntentChoice::Card(CardDeclaration::tagged(tag.clone()))
    } else if draft.card {
        let id = FirmwareId::new(draft.card_firmware_id.trim())
            .map_err(|error| format!("card firmware id: {error}"))?;
        let version = FirmwareVersion::new(draft.card_firmware_version.trim())
            .map_err(|error| format!("card firmware version: {error}"))?;
        IntentChoice::Card(CardDeclaration::user_declared(id, version))
    } else if draft.malformed {
        return Err(
            "One or more images carry a malformed card render tag. Select Card contribution and declare the firmware, or remove those files."
                .to_owned(),
        );
    } else if draft.recipe {
        IntentChoice::Recipe(draft.target.trim().to_owned())
    } else {
        IntentChoice::Native
    };
    Ok(GroupSettings {
        kind: ContributionKind::Library,
        intent,
        body: draft.body.trim().to_owned(),
        firmware: if unmapped && draft.firmware.trim().is_empty() {
            "unknown".to_owned()
        } else {
            draft.firmware.trim().to_owned()
        },
        sim: if unmapped {
            looklab_upload::SimSelection::UNRESOLVED_WIRE.to_owned()
        } else {
            draft.sim.trim().to_owned()
        },
        community_snapshot_version: draft.snapshot_version,
        controls: entries,
        render_class,
        monochrome_authorization,
    })
}

async fn prepared_images<'a>(
    groups: impl IntoIterator<Item = &'a ProcessedGroup>,
) -> Result<Vec<PreparedImageView>, String> {
    let mut images = Vec::new();
    for group in groups {
        if group.images.len() != group.blobs.len() {
            return Err("Some prepared samples are missing.".to_owned());
        }
        for (summary, blob) in group.images.iter().zip(&group.blobs) {
            images.push(PreparedImageView {
                blob: blob.bytes().await?,
                metadata: summary.metadata.clone(),
                removed: summary.removed.clone(),
                rerender_group: summary.rerender_group,
                alignment: summary.alignment,
                dr_priority: summary.dr_priority,
            });
        }
    }
    Ok(images)
}

fn group_settings_for(
    group: &ContributionGroup,
    images: &[PreparedImageView],
    snapshot_version: u64,
    catalog: Option<&GroupCatalog>,
) -> Result<GroupSettings, String> {
    if images
        .iter()
        .any(|image| image.dr_priority != group.dr_priority)
    {
        return Err("Prepared camera mode evidence differs from the checked group. Return to Check groups and prepare again.".to_owned());
    }
    let card_tag = images
        .iter()
        .find_map(|image| image.metadata.render_tag.clone());
    let malformed = group.malformed
        || images
            .iter()
            .any(|image| image.metadata.render_tag_malformed);
    let schema = catalog.and_then(|catalog| catalog.schema_for(group));
    let (firmware, monochrome) = if schema.is_some_and(looklab_schema::ControlSchema::needs_mapping)
    {
        let first = images.first().ok_or("This batch has no prepared photos.")?;
        (
            first.metadata.firmware_for_unmapped(),
            first.metadata.makernote_reports_monochrome(),
        )
    } else {
        (group.fields.firmware.as_str(), group.is_monochrome())
    };
    group_settings(DraftGroup {
        body: &group.fields.body,
        firmware,
        sim: &group.fields.sim,
        controls: &group.fields.controls,
        schema,
        reproduced: &group.reproduced,
        unmapped: &group.unmapped,
        snapshot_version,
        recipe: group.fields.recipe,
        target: &group.fields.target,
        card: group.fields.card || card_tag.is_some(),
        tag: card_tag.as_ref(),
        malformed,
        blocked: group.blocked.as_deref(),
        card_firmware_id: &group.fields.card_firmware_id,
        card_firmware_version: &group.fields.card_firmware_version,
        monochrome,
        monochrome_opt_in: group.fields.monochrome_opt_in,
        dr_priority: group.dr_priority,
    })
}

fn batch_has_serial(pairing: &PairingPlan, group: &ContributionGroup) -> bool {
    pairing
        .groups
        .iter()
        .filter(|pair| group.raws.iter().any(|raw| raw == &pair.raw))
        .any(|pair| {
            std::iter::once(&pair.raw)
                .chain(pair.jpegs.iter())
                .any(|name| {
                    pairing
                        .facts
                        .iter()
                        .any(|fact| &fact.name == name && fact.has_serial)
                })
        })
}

pub(crate) async fn run_files(
    pairing: &PairingPlan,
    files: &[LocalFile],
    count: u32,
) -> Result<(Vec<ProcessedGroup>, Vec<SeedRow>, Vec<FailureRow>), String> {
    let batches = BatchSet::covering(pairing);
    run_files_progress(pairing, &batches, files, count, None).await
}

enum PairOutcome {
    Prepared {
        groups: Vec<ProcessedGroup>,
        seed: SeedRow,
        omissions: Vec<FailureRow>,
    },
    Failed(Vec<FailureRow>),
    /// Every JPEG in the pair was left out, so there is nothing to prepare.
    Skipped,
}

/// The renderer of one JPEG in a pair, when both files' facts are known.
fn renderer_for(
    pairing: &PairingPlan,
    pair: &looklab_wasm::PairGroup,
    name: &str,
) -> Option<looklab_meta::Renderer> {
    let raw = pairing.facts.iter().find(|fact| fact.name == pair.raw)?;
    let render = pairing.facts.iter().find(|fact| fact.name == name)?;
    Some(looklab_meta::classify_renderer(
        looklab_meta::RendererEvidence {
            software: render.software.as_deref(),
            makernotes: render.has_makernotes,
            raw_makernotes: raw.has_makernotes,
            raw_firmware: raw.firmware.as_deref(),
        },
    ))
}

fn renderer_exclusion(name: &str, renderer: looklab_meta::Renderer) -> Option<FailureRow> {
    match renderer {
        looklab_meta::Renderer::Camera => None,
        looklab_meta::Renderer::Editor { app } => Some(FailureRow {
            name: name.to_owned(),
            message: format!(
                "Exported from {}. Edited exports measure your edit, not the camera's look.",
                app.name()
            ),
            kind: FailureKind::EditorExport,
        }),
        looklab_meta::Renderer::Resaved { .. } => Some(FailureRow {
            name: name.to_owned(),
            message: "This JPEG has no camera settings. Use the original from the memory card."
                .to_owned(),
            kind: FailureKind::Resaved,
        }),
    }
}

/// Drops JPEGs already excluded at the drop step so processing does not repeat them.
fn without_excluded_renders(pairing: &PairingPlan, rows: &[FailureRow]) -> PairingPlan {
    if rows.is_empty() {
        return pairing.clone();
    }
    let names = rows
        .iter()
        .map(|row| row.name.as_str())
        .collect::<HashSet<_>>();
    PairingPlan {
        groups: pairing
            .groups
            .iter()
            .filter_map(|group| {
                let jpegs = group
                    .jpegs
                    .iter()
                    .filter(|name| !names.contains(name.as_str()))
                    .cloned()
                    .collect::<Vec<_>>();
                (!jpegs.is_empty()).then(|| looklab_wasm::PairGroup {
                    raw: group.raw.clone(),
                    jpegs,
                })
            })
            .collect(),
        unpaired: pairing.unpaired.clone(),
        facts: pairing.facts.clone(),
    }
}

fn exclusion_rows(readings: &[PairReading]) -> Vec<FailureRow> {
    readings
        .iter()
        .filter_map(|reading| reading.exclusion.clone())
        .collect()
}

/// Every renderer exclusion in a pairing plan, so resets can restore them.
fn render_exclusion_rows(pairing: &PairingPlan) -> Vec<FailureRow> {
    pairing
        .groups
        .iter()
        .flat_map(|pair| {
            pair.jpegs.iter().filter_map(|name| {
                renderer_for(pairing, pair, name)
                    .and_then(|renderer| renderer_exclusion(name, renderer))
            })
        })
        .collect()
}

fn merge_failure_rows(rows: &mut Vec<FailureRow>, extra: Vec<FailureRow>) {
    for row in extra {
        if !rows
            .iter()
            .any(|known| known.name == row.name && known.message == row.message)
        {
            rows.push(row);
        }
    }
}

/// The pair's usable JPEGs, and a listing row for every JPEG left out.
fn split_renders(
    pairing: &PairingPlan,
    pair: &looklab_wasm::PairGroup,
    excluded: &HashSet<String>,
) -> (Vec<RenderFile>, Vec<FailureRow>) {
    let mut usable = Vec::with_capacity(pair.jpegs.len());
    let mut rows = Vec::new();
    for name in &pair.jpegs {
        if excluded.contains(name) {
            rows.push(FailureRow {
                name: name.clone(),
                message: MONOCHROME_UNSELECTED.to_owned(),
                kind: FailureKind::Other,
            });
        } else if let Some(render) = RenderFile::new(name) {
            if let Some(row) = renderer_for(pairing, pair, name)
                .and_then(|renderer| renderer_exclusion(name, renderer))
            {
                rows.push(row);
            } else {
                usable.push(render);
            }
        } else {
            rows.push(FailureRow {
                name: name.clone(),
                message: "the JPEG file name is invalid".to_owned(),
                kind: FailureKind::Other,
            });
        }
    }
    (usable, rows)
}

async fn prepare_pair(
    worker: &mut PrepWorker,
    pair: &looklab_wasm::PairGroup,
    jpegs: &[RenderFile],
    files: &[LocalFile],
    batches: &BatchSet,
    progress: Option<OnPrepared<'_>>,
) -> PairOutcome {
    let report = |detail: String| {
        if progress.is_none_or(|progress| progress(Some(&detail))) {
            Ok(())
        } else {
            Err("Preparation stopped.".to_owned())
        }
    };
    let mut omissions = Vec::new();
    let result: Result<(Vec<ProcessedGroup>, SeedRow), String> = async {
        let start = performance_now();
        let raw = find_file(files, &pair.raw)
            .ok_or_else(|| "the RAW is no longer available".to_owned())?;
        let renders = jpegs
            .iter()
            .map(|render| {
                let file = find_file(files, render.as_str()).ok_or_else(|| {
                    format!("{}: the JPEG is no longer available", render.as_str())
                })?;
                let batch = batches.batch_of(render).ok_or_else(|| {
                    format!("{}: the JPEG has no confirmed batch", render.as_str())
                })?;
                Ok((file, batch))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let total = renders.len();
        let mut accepted = Vec::with_capacity(total);
        let mut seed = [0u8; 32];
        let crypto = web_sys::window()
            .and_then(|window| window.crypto().ok())
            .ok_or_else(|| "crypto.getRandomValues is unavailable".to_owned())?;
        crypto
            .get_random_values_with_u8_array(&mut seed)
            .map_err(|_| "crypto.getRandomValues failed".to_owned())?;
        for (index, (file, _)) in renders.iter().enumerate() {
            report(format!(
                "{}: checking {} ({}/{total}; {} accepted, {} omitted)",
                pair.raw,
                file.name(),
                index + 1,
                accepted.len(),
                omissions.len()
            ))?;
            let reply = if accepted.is_empty() {
                // A rejected first JPEG leaves no active group. The next
                // reference starts with only the remaining candidates.
                worker
                    .call(
                        module_fn_id(ModuleFunction::BeginPrepare),
                        begin_prepare_request(
                            raw.bytes().await?,
                            file.bytes().await?,
                            PRIOR_VERSION,
                            seed,
                            (total - index) as u32,
                        ),
                    )
                    .await
            } else {
                worker
                    .call(
                        module_fn_id(ModuleFunction::ObserveJpeg),
                        observe_jpeg_request(file.bytes().await?),
                    )
                    .await
            }
            .map_err(|error| format!("{}: {}", file.name(), error.message()))?;
            match decode_prepare_stage_reply(&reply.bytes)
                .map_err(|error| format!("{}: {error}", file.name()))?
            {
                None => accepted.push(index),
                Some(message) => omissions.push(FailureRow {
                    name: file.name().to_owned(),
                    message,
                    kind: FailureKind::Alignment,
                }),
            }
        }
        if accepted.is_empty() {
            return Err("no JPEG passed independent alignment".to_owned());
        }
        report(format!(
            "{}: selecting shared samples for {} accepted JPEGs ({} omitted)",
            pair.raw,
            accepted.len(),
            omissions.len()
        ))?;
        let reply = worker
            .call(
                module_fn_id(ModuleFunction::FinishPrepare),
                finish_prepare_request(),
            )
            .await
            .map_err(|error| error.message())?;
        if let Some(message) =
            decode_prepare_stage_reply(&reply.bytes).map_err(|error| error.to_string())?
        {
            return Err(message);
        }

        let mut groups: Vec<ProcessedGroup> = Vec::new();
        let mut slots: HashMap<BatchId, usize> = HashMap::new();
        let accepted_names = accepted
            .iter()
            .map(|&index| jpegs[index].as_str().to_owned())
            .collect();
        for (index, original_index) in accepted.into_iter().enumerate() {
            let render = &jpegs[original_index];
            let (file, batch) = renders[original_index];
            report(format!(
                "{}: sampling {} (accepted JPEG {}; {} omitted)",
                pair.raw,
                file.name(),
                index + 1,
                omissions.len()
            ))?;
            let reply = worker
                .call(
                    module_fn_id(ModuleFunction::SampleJpeg),
                    sample_jpeg_request(index as u32, file.bytes().await?),
                )
                .await
                .map_err(|error| format!("{}: {}", file.name(), error.message()))?;
            let image = decode_sample_jpeg_reply(&reply.bytes)
                .map_err(|error| format!("{}: {error}", file.name()))?;
            let blob = PreparedBlob::from_bytes(image.blob)?;
            let slot = *slots.entry(batch).or_insert_with(|| {
                let first = groups.is_empty();
                let slot = groups.len();
                groups.push(ProcessedGroup {
                    raw: pair.raw.clone(),
                    renders: Vec::new(),
                    batch,
                    images: Vec::new(),
                    blobs: Vec::new(),
                    bytes_in: if first { raw.size() } else { 0 },
                    millis: 0.0,
                    memory: 0,
                });
                slot
            });
            let group = &mut groups[slot];
            group.renders.push(render.clone());
            group.bytes_in += file.size();
            group.images.push(PrepSummary {
                blob_len: blob.len(),
                metadata: image.metadata,
                removed: image.removed,
                rerender_group: image.rerender_group,
                alignment: image.alignment,
                dr_priority: image.dr_priority,
            });
            group.blobs.push(blob);
        }
        if let Some(first) = groups.first_mut() {
            first.millis = performance_now() - start;
        }
        for group in &mut groups {
            group.memory = worker.memory();
        }
        Ok((
            groups,
            SeedRow {
                name: pair.raw.clone(),
                seed,
                accepted_jpegs: Some(accepted_names),
            },
        ))
    }
    .await;
    match result {
        Ok((groups, seed)) => PairOutcome::Prepared {
            groups,
            seed,
            omissions,
        },
        Err(error) => {
            omissions.push(pair_failure_row(pair, error));
            PairOutcome::Failed(omissions)
        }
    }
}

fn pair_failed(pair: &looklab_wasm::PairGroup, message: String) -> PairOutcome {
    PairOutcome::Failed(vec![pair_failure_row(pair, message)])
}

fn pair_failure_row(pair: &looklab_wasm::PairGroup, message: String) -> FailureRow {
    FailureRow {
        name: pair.raw.clone(),
        message: format!("All JPEGs paired with this RAW were left out: {message}"),
        kind: FailureKind::Other,
    }
}

fn lane_indices(count: usize, lanes: usize) -> Vec<Vec<usize>> {
    let mut lanes: Vec<Vec<usize>> = (0..lanes.max(1).min(count.max(1)))
        .map(|_| Vec::new())
        .collect();
    let lane_count = lanes.len();
    for index in 0..count {
        lanes[index % lane_count].push(index);
    }
    lanes
}

fn validate_batch_sims(batches: &BatchSet, catalog: Option<&GroupCatalog>) -> Result<(), String> {
    for group in batches.groups() {
        if !group.is_sent() {
            continue;
        }
        let monochrome = group.is_monochrome();
        let schema = catalog
            .and_then(|catalog| catalog.schema_for(group))
            .ok_or_else(|| {
                "Camera settings did not load. Check the camera before processing.".to_owned()
            })?;
        if schema.needs_mapping() {
            continue;
        }
        let sim =
            looklab_schema::SimKey::new(&group.fields.sim).map_err(|error| error.to_string())?;
        let epoch = schema
            .resolve_firmware(&group.fields.firmware)
            .ok_or_else(|| "This firmware isn't listed in the camera's settings.".to_owned())?
            .epoch;
        let native = epoch
            .native_sims
            .iter()
            .find(|native| native.key == sim)
            .ok_or_else(|| {
                "This built-in look isn't listed in the camera's settings.".to_owned()
            })?;
        if monochrome && !group.fields.card && !native.monochrome {
            return Err(
                "This batch holds B&W renders but declares a colour film simulation. Enter the B&W film simulation the camera recorded."
                    .to_owned(),
            );
        }
        if monochrome {
            let family = group.family.as_ref().ok_or_else(|| {
                "This B&W batch could not be classified against the camera's settings.".to_owned()
            })?;
            if !epoch.supports_monochrome_intake(family) {
                return Err("The camera's settings do not support B&W measurements yet.".to_owned());
            }
        }
        if !monochrome && !group.fields.card && native.monochrome {
            return Err(
                "This batch declares a B&W film simulation but none of its renders are B&W. Enter the colour film simulation the camera recorded."
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// A stage message, or `None` when a capture has finished (including failures).
type OnPrepared<'a> = &'a dyn Fn(Option<&str>) -> bool;

async fn run_files_progress(
    pairing: &PairingPlan,
    batches: &BatchSet,
    files: &[LocalFile],
    count: u32,
    progress: Option<OnPrepared<'_>>,
) -> Result<(Vec<ProcessedGroup>, Vec<SeedRow>, Vec<FailureRow>), String> {
    if pairing.groups.is_empty() {
        return Ok((Vec::new(), Vec::new(), Vec::new()));
    }
    // A large rerender drop can have much more resident decoder state than its
    // compressed RAW suggests; don't run another capture beside it.
    let large_capture = pairing.groups.iter().any(|pair| {
        std::iter::once(&pair.raw)
            .chain(&pair.jpegs)
            .filter_map(|name| find_file(files, name))
            .map(LocalFile::size)
            .sum::<u64>()
            > looklab_wasm::WORKER_BUDGET_BYTES
    });
    let count = if large_capture {
        1
    } else {
        count.clamp(1, max_worker_count())
    };
    let lanes = lane_indices(pairing.groups.len(), count as usize);
    let monochrome: HashSet<String> = batches
        .groups()
        .iter()
        .flat_map(|group| &group.monochrome)
        .map(|render| render.file.clone())
        .collect();
    let selected: HashSet<String> = batches
        .groups()
        .iter()
        .filter(|group| group.fields.monochrome_opt_in)
        .flat_map(|group| &group.monochrome)
        .map(|render| render.file.clone())
        .collect();
    let excluded: HashSet<String> = monochrome.difference(&selected).cloned().collect();
    let mut futures: Vec<Lane<'_, PairOutcomes>> = Vec::with_capacity(lanes.len());
    for indices in lanes {
        let excluded = &excluded;
        futures.push(Box::pin(async move {
            let mut worker: Option<PrepWorker> = None;
            let mut outcomes = Vec::with_capacity(indices.len());
            for index in indices {
                if worker.as_ref().is_some_and(PrepWorker::should_recycle) {
                    worker = None;
                }
                let pair = &pairing.groups[index];
                let (usable, refusals) = split_renders(pairing, pair, excluded);
                let outcome = if usable.is_empty() {
                    PairOutcome::Skipped
                } else {
                    match worker.take().map_or_else(PrepWorker::spawn, Ok) {
                        Ok(mut active) => {
                            let outcome =
                                prepare_pair(&mut active, pair, &usable, files, batches, progress)
                                    .await;
                            // A failed read or module reply may leave selection
                            // state live. Never reuse that instance.
                            if !matches!(&outcome, PairOutcome::Failed(_)) {
                                worker = Some(active);
                            }
                            outcome
                        }
                        Err(error) => pair_failed(pair, error),
                    }
                };
                if progress.is_some_and(|progress| !progress(None)) {
                    break;
                }
                outcomes.push((index, outcome, refusals));
            }
            outcomes
        }));
    }
    let mut outcomes = Vec::new();
    for lane in join_all(futures).await {
        outcomes.extend(lane);
    }
    outcomes.sort_by_key(|(index, ..)| *index);
    let mut groups = Vec::new();
    let mut seed_rows = Vec::new();
    let mut failures = Vec::new();
    for (_, outcome, refusals) in outcomes {
        failures.extend(refusals);
        match outcome {
            PairOutcome::Prepared {
                groups: prepared,
                seed,
                omissions,
            } => {
                groups.extend(prepared);
                seed_rows.push(seed);
                failures.extend(omissions);
            }
            PairOutcome::Failed(rows) => failures.extend(rows),
            PairOutcome::Skipped => {}
        }
    }
    let mut card_failures = check_card_tags(&mut groups).await;
    failures.append(&mut card_failures);
    Ok((groups, seed_rows, failures))
}

type Lane<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;
type PairOutcomes = Vec<(usize, PairOutcome, Vec<FailureRow>)>;

struct JoinAll<'a, T> {
    futures: Vec<Lane<'a, T>>,
    results: Vec<Option<T>>,
}

impl<T: Unpin> Future for JoinAll<'_, T> {
    type Output = Vec<T>;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut ready = 0;
        for (index, future) in this.futures.iter_mut().enumerate() {
            if this.results[index].is_some() {
                ready += 1;
                continue;
            }
            if let Poll::Ready(value) = future.as_mut().poll(context) {
                this.results[index] = Some(value);
                ready += 1;
            }
        }
        if ready == this.futures.len() {
            Poll::Ready(this.results.iter_mut().filter_map(Option::take).collect())
        } else {
            Poll::Pending
        }
    }
}

async fn join_all<'a, T: Unpin>(futures: Vec<Lane<'a, T>>) -> Vec<T> {
    JoinAll {
        results: futures.iter().map(|_| None).collect(),
        futures,
    }
    .await
}

async fn check_card_tags(groups: &mut [ProcessedGroup]) -> Vec<FailureRow> {
    let mut expected: HashMap<BatchId, RenderTag> = HashMap::new();
    for group in groups.iter() {
        let tag = group
            .images
            .iter()
            .find_map(|image| image.metadata.render_tag.clone());
        if let Some(tag) = tag {
            expected.entry(group.batch).or_insert(tag);
        }
    }
    let mut failures = Vec::new();
    for group in groups {
        let batch_tag = expected.get(&group.batch);
        let mut drop = Vec::new();
        for (index, image) in group.images.iter().enumerate() {
            if image.metadata.render_tag_malformed {
                if batch_tag.is_some() {
                    drop.push((
                        index,
                        "the render tag is malformed; declare the firmware or exclude this file"
                            .to_owned(),
                    ));
                }
                continue;
            }
            let Some(tag) = image.metadata.render_tag.as_ref() else {
                continue;
            };
            if batch_tag.is_some_and(|first| first != tag) {
                drop.push((
                    index,
                    "the render tag differs from the first tag in this batch".to_owned(),
                ));
                continue;
            }
            match data::card(
                tag.look_slug.as_str(),
                tag.look_version.as_str(),
                data::CardUse::VerifyRenderTag,
            )
            .await
            {
                Ok(bytes) => match check_card(tag, &bytes) {
                    Ok(()) => {}
                    Err(CardCheckError::CidMismatch) => drop.push((
                        index,
                        format!(
                            "cid {} does not match the published card for {}@{}",
                            tag.cid_prefix_hex(),
                            tag.look_slug,
                            tag.look_version
                        ),
                    )),
                    Err(error) => drop.push((index, error.to_string())),
                },
                Err(error) => drop.push((index, error)),
            }
        }
        for (index, reason) in drop.into_iter().rev() {
            group.blobs.remove(index);
            group.images.remove(index);
            let render = group.renders.remove(index);
            failures.push(FailureRow {
                name: render.as_str().to_owned(),
                message: format!("excluded: {reason}"),
                kind: FailureKind::Other,
            });
        }
    }
    failures
}

fn group_failures(rows: Vec<FailureRow>) -> Vec<(String, Vec<FailureRow>)> {
    let mut groups: Vec<(String, Vec<FailureRow>)> = Vec::new();
    for row in rows {
        match groups
            .iter_mut()
            .find(|(message, _)| *message == row.message)
        {
            Some((_, rows)) => rows.push(row),
            None => groups.push((row.message.clone(), vec![row])),
        }
    }
    groups
}

fn excluded_files(rows: Vec<FailureRow>) -> impl IntoView {
    let groups = group_failures(rows)
        .into_iter()
        .map(|(message, rows)| {
            let count = rows.len();
            let editor = rows
                .first()
                .is_some_and(|row| row.kind == FailureKind::EditorExport);
            view! {
                <details class="disclosure excluded-files">
                    <summary>{format!("{count} {} left out: {message}", if count == 1 { "file" } else { "files" })}</summary>
                    <ul>
                        {rows.into_iter().map(|row| view! {
                            <li>{row.name}</li>
                        }).collect_view()}
                    </ul>
                    {editor.then(|| view! {
                        <p class="muted">
                            "A look you made in an editing app can be added as a custom look. "
                            <a href=crate::base::site_url("/community/propose?kind=lut_look")>"Add it as a custom look"</a>
                            "."
                        </p>
                    })}
                </details>
            }
        })
        .collect_view();
    view! {
        <div class="excluded-list">
            {groups}
            <p class="muted">
                "Camera not listed? "
                <a href=crate::base::site_url("/community/propose?kind=body")>"Add it with a sample file"</a>
                "."
            </p>
        </div>
    }
}

fn confirmations_to_send<T>(
    envelopes: BTreeMap<String, T>,
    sending: &BTreeSet<String>,
) -> Vec<(String, T)> {
    envelopes
        .into_iter()
        .filter(|(id, _)| sending.contains(id))
        .collect()
}

/// Prepared renders by batch class, counting B&W only with its per-batch consent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PreparedRenderCounts {
    colour: usize,
    monochrome: usize,
    priority: usize,
}

impl PreparedRenderCounts {
    fn describe(self) -> String {
        let colour_unit = if self.colour == 1 {
            "render"
        } else {
            "renders"
        };
        let monochrome_unit = if self.monochrome == 1 {
            "render"
        } else {
            "renders"
        };
        let ordinary = match (self.colour, self.monochrome) {
            (0, 0) => "0 usable renders".to_owned(),
            (0, monochrome) => format!("{monochrome} B&W {monochrome_unit}"),
            (colour, 0) => format!("{colour} colour {colour_unit}"),
            (colour, monochrome) => {
                format!("{colour} colour {colour_unit} and {monochrome} B&W {monochrome_unit}")
            }
        };
        if self.priority > 0 {
            let unit = if self.priority == 1 {
                "render"
            } else {
                "renders"
            };
            format!(
                "{ordinary} and {} DR-P {unit} retained pending mode support",
                self.priority
            )
        } else {
            ordinary
        }
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    }
}

fn prepared_render_counts(
    processed: &[ProcessedGroup],
    batches: &BatchSet,
) -> PreparedRenderCounts {
    let mut counts = PreparedRenderCounts::default();
    for group in processed {
        let Some(batch) = batches.get(group.batch).filter(|batch| batch.is_sent()) else {
            continue;
        };
        if batch.dr_priority.is_some() {
            counts.priority += group.images.len();
        } else if !batch.is_monochrome() {
            counts.colour += group.images.len();
        } else {
            counts.monochrome += group.images.len();
        }
    }
    counts
}

fn find_file<'a>(files: &'a [LocalFile], name: &str) -> Option<&'a LocalFile> {
    files.iter().find(|file| file.name() == name)
}

fn performance_now() -> f64 {
    web_sys::window()
        .and_then(|window| window.performance())
        .map(|performance| performance.now())
        .unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn draft(card: bool, malformed: bool) -> DraftGroup<'static> {
        DraftGroup {
            body: "fujifilm/x-t5",
            firmware: "1.00",
            sim: "provia",
            controls: "",
            schema: None,
            reproduced: &[],
            unmapped: &[],
            snapshot_version: 0,
            recipe: false,
            target: "",
            card,
            tag: None,
            malformed,
            blocked: None,
            card_firmware_id: "acme-sim",
            card_firmware_version: "2.0.1",
            monochrome: false,
            monochrome_opt_in: false,
            dr_priority: None,
        }
    }

    fn summary() -> PrepSummary {
        PrepSummary {
            metadata: looklab_upload::ManifestMetadata {
                make: None,
                model: None,
                firmware: None,
                lens_model: None,
                focal_length_mm: None,
                iso: None,
                shutter_seconds: None,
                aperture_f_number: None,
                exposure_compensation_ev: None,
                as_shot_wb: None,
                capture_month: None,
                software: None,
                render_tag: None,
                render_tag_malformed: false,
                look: None,
            },
            removed: Vec::new(),
            rerender_group: None,
            alignment: looklab_wasm::AlignmentSummary {
                correlation: 0.0,
                residual_px: 0.0,
            },
            blob_len: 0,
            dr_priority: None,
        }
    }

    fn prepared_image() -> PreparedImageView {
        let summary = summary();
        PreparedImageView {
            blob: Vec::new(),
            metadata: summary.metadata,
            removed: Vec::new(),
            rerender_group: None,
            alignment: summary.alignment,
            dr_priority: None,
        }
    }

    #[test]
    fn retry_replaces_a_whole_capture_without_touching_unaffected_or_failed_retries() {
        let group = |raw: &str, names: &[&str], byte: u8| ProcessedGroup {
            raw: raw.to_owned(),
            renders: names
                .iter()
                .map(|name| RenderFile::new(name).unwrap())
                .collect(),
            batch: BatchId(1),
            images: names.iter().map(|_| summary()).collect(),
            blobs: names
                .iter()
                .map(|_| PreparedBlob::from_bytes(vec![byte]).unwrap())
                .collect(),
            bytes_in: 1,
            millis: 1.0,
            memory: 0,
        };
        let seed = |raw: &str, names: &[&str], byte: u8| SeedRow {
            name: raw.to_owned(),
            seed: [byte; 32],
            accepted_jpegs: Some(names.iter().map(|name| (*name).to_owned()).collect()),
        };
        let omission = |name: &str| FailureRow {
            name: name.to_owned(),
            message: "alignment rejected".to_owned(),
            kind: FailureKind::Alignment,
        };
        let pairing = PairingPlan {
            groups: [
                ("a.raf", vec!["a.jpg", "a.jpeg"]),
                ("b.raf", vec!["b.jpg"]),
                ("c.raf", vec!["c.jpg", "c.jpeg"]),
            ]
            .into_iter()
            .map(|(raw, names)| looklab_wasm::PairGroup {
                raw: raw.to_owned(),
                jpegs: names.into_iter().map(str::to_owned).collect(),
            })
            .collect(),
            unpaired: Vec::new(),
            facts: Vec::new(),
        };
        let unchanged = group("b.raf", &["b.jpg"], 2);
        let failed_retry = group("c.raf", &["c.jpg"], 3);
        let old = RestoredPrepared {
            groups: vec![
                group("a.raf", &["a.jpg"], 1),
                unchanged.clone(),
                failed_retry.clone(),
            ],
            seeds: vec![
                seed("a.raf", &["a.jpg"], 1),
                seed("b.raf", &["b.jpg"], 2),
                seed("c.raf", &["c.jpg"], 3),
            ],
            failures: vec![omission("a.jpeg"), omission("c.jpeg")],
        };
        let retry_plan = retry_pairing(&pairing, &old.failures);
        assert_eq!(
            retry_plan
                .groups
                .iter()
                .map(|pair| pair.raw.as_str())
                .collect::<Vec<_>>(),
            ["a.raf", "c.raf"]
        );
        assert_eq!(retry_plan.groups[0].jpegs, ["a.jpg", "a.jpeg"]);
        let new_group = group("a.raf", &["a.jpg", "a.jpeg"], 9);
        let fresh = RestoredPrepared {
            groups: vec![new_group.clone(), group("c.raf", &["c.jpeg"], 8)],
            seeds: vec![
                seed("a.raf", &["a.jpg", "a.jpeg"], 9),
                seed("c.raf", &["c.jpeg"], 8),
            ],
            failures: vec![omission("c.jpg")],
        };
        let retry = merge_retry(old, fresh, &retry_plan);
        assert_eq!(retry.replaced, 1);
        assert_eq!(retry.sources, vec![None, Some(1), Some(2)]);
        assert_eq!(
            retry.snapshot.groups,
            vec![new_group, unchanged, failed_retry]
        );
        assert_eq!(
            retry.snapshot.seeds,
            vec![
                seed("b.raf", &["b.jpg"], 2),
                seed("c.raf", &["c.jpg"], 3),
                seed("a.raf", &["a.jpg", "a.jpeg"], 9),
            ]
        );
        assert_eq!(retry.snapshot.failures, vec![omission("c.jpeg")]);
    }

    #[test]
    fn prepared_chunk_and_legacy_draft_restore_the_same_exact_group() {
        let routing = BatchSet::from_readings(&[reading("a.raf", "fujifilm", "x-t5", "provia", 0)]);
        let render = routing.groups()[0].renders[0].clone();
        let mut image = prepared_image();
        image.blob = vec![0, 1, 254, 255];
        image.metadata.focal_length_mm = Some(f64::from_bits(0x4042_4000_0000_0001));
        image.metadata.lens_model = Some("lens".to_owned());
        image.removed = vec!["location".to_owned()];
        image.rerender_group = Some([7; 16]);
        image.alignment.correlation = f64::from_bits(0x3fee_0000_0000_0001);
        let group = DraftPreparedGroup {
            raw: "a.raf".to_owned(),
            renders: vec![render],
            images: vec![image.clone()],
            bytes_in: 1024,
            millis: 17.125,
            memory: 2048,
        };
        let bytes = postcard::to_allocvec(&group).unwrap();
        let binary =
            restore_prepared_group(postcard::from_bytes(&bytes).unwrap(), &routing).unwrap();
        let legacy = LegacyBinaryGroup {
            raw: group.raw.clone(),
            renders: group.renders.clone(),
            images: vec![LegacyBinaryImage {
                blob: image.blob.clone(),
                metadata: image.metadata.clone(),
                removed: image.removed.clone(),
                rerender_group: image.rerender_group,
                alignment: image.alignment,
            }],
            bytes_in: group.bytes_in,
            millis: group.millis,
            memory: group.memory,
        };
        let legacy_bytes = postcard::to_allocvec(&legacy).unwrap();
        let decoded = postcard::from_bytes::<LegacyBinaryGroup>(&legacy_bytes).unwrap();
        let restored_v1 = restore_prepared_group(decoded.into(), &routing).unwrap();
        assert_eq!(restored_v1, binary);
        let seeds = vec![SeedRow {
            name: "a.raf".to_owned(),
            seed: [4; 32],
            accepted_jpegs: None,
        }];
        let failures = vec![FailureRow {
            name: "b.jpg".to_owned(),
            message: "Not paired".to_owned(),
            kind: FailureKind::Other,
        }];
        let text = serde_json::json!({
            "groups": [legacy],
            "seeds": &seeds,
            "failures": &failures,
        })
        .to_string();
        let restored = restore_legacy_prepared(&text, &routing).unwrap();
        assert_eq!(restored.groups, vec![binary.clone()]);
        assert_eq!(restored.seeds, seeds);
        assert_eq!(restored.failures, failures);
        let handle = binary.blobs[0].clone();
        assert_eq!(handle.len(), image.blob.len());
        let mut readback = block_on(handle.bytes()).unwrap();
        readback[0] ^= 255;
        assert_ne!(readback, image.blob);
        assert_eq!(block_on(handle.bytes()).unwrap(), image.blob);
        let images = block_on(prepared_images(&[binary])).unwrap();
        assert_eq!(images, vec![image.clone()]);
        let resaved = DraftPreparedGroup {
            images: images.clone(),
            ..group
        };
        assert_eq!(postcard::to_allocvec(&resaved).unwrap(), bytes);
        assert_eq!(
            images[0].metadata.focal_length_mm.unwrap().to_bits(),
            image.metadata.focal_length_mm.unwrap().to_bits()
        );
        assert_eq!(
            images[0].alignment.correlation.to_bits(),
            image.alignment.correlation.to_bits()
        );

        let mut excluded = routing;
        let batch = excluded.groups()[0].id;
        excluded.update(batch, |group| {
            group.excluded_unresolved = Some("missing settings".to_owned())
        });
        assert!(restore_legacy_prepared(&text, &excluded).is_none());
        assert!(restore_prepared_group(postcard::from_bytes(&bytes).unwrap(), &excluded).is_none());
    }

    #[test]
    fn priority_prepared_draft_retains_per_render_evidence_and_rejects_changed_routing() {
        let mut read = reading("a.raf", "fujifilm", "x100vi", "provia", 0);
        let evidence = DrPriorityEvidence {
            selector: Some(1),
            auto_strength: Some(2),
            fixed_strength: None,
        };
        read.dr_priority = Some(evidence);
        let routing = BatchSet::from_readings(&[read.clone()]);
        let mut image = prepared_image();
        image.dr_priority = Some(evidence);
        let group = DraftPreparedGroup {
            raw: read.raw.clone(),
            renders: vec![read.render.clone()],
            images: vec![image.clone()],
            bytes_in: 1,
            millis: 1.0,
            memory: 2,
        };
        let bytes = postcard::to_allocvec(&group).unwrap();
        let restored =
            restore_prepared_group(postcard::from_bytes(&bytes).unwrap(), &routing).unwrap();
        assert_eq!(block_on(prepared_images(&[restored])).unwrap(), vec![image]);
        read.dr_priority = None;
        let ordinary = BatchSet::from_readings(&[read]);
        assert!(restore_prepared_group(postcard::from_bytes(&bytes).unwrap(), &ordinary).is_none());
    }

    fn reading(raw: &str, make: &str, model: &str, sim: &str, control: i64) -> PairReading {
        render_reading(
            raw,
            &format!("{raw}.jpg"),
            make,
            model,
            sim,
            control,
            "1.00",
        )
    }

    fn render_reading(
        raw: &str,
        render: &str,
        make: &str,
        model: &str,
        sim: &str,
        control: i64,
        firmware: &str,
    ) -> PairReading {
        PairReading {
            raw: raw.to_owned(),
            render: RenderFile::new(render).expect("render name"),
            camera: Some(CameraKey {
                make: Some(make.to_owned()),
                model: Some(model.to_owned()),
            }),
            body: format!("{make}/{model}"),
            epoch: Some(1),
            firmware: firmware.to_owned(),
            sim: Some(sim.to_owned()),
            controls: vec![("color".to_owned(), control)],
            unavailable: Vec::new(),
            unmapped: Vec::new(),
            card: None,
            malformed: false,
            ready: true,
            blocked: None,
            render_class: RenderClass::Colour,
            family: None,
            mono_filter: None,
            monochrome: Vec::new(),
            note: None,
            exclusion: None,
            dr_priority: None,
        }
    }

    fn file_fact(
        name: &str,
        kind: looklab_wasm::pairing::FileKindView,
        software: Option<&str>,
        has_makernotes: bool,
    ) -> looklab_wasm::pairing::FileFacts {
        looklab_wasm::pairing::FileFacts {
            name: name.to_owned(),
            kind,
            make: Some("fujifilm".to_owned()),
            model: Some("x-t5".to_owned()),
            firmware: Some("1.00".to_owned()),
            has_serial: false,
            software: software.map(str::to_owned),
            has_makernotes,
            render_tag: None,
            render_tag_malformed: false,
        }
    }

    fn plan_for(
        pair: &looklab_wasm::PairGroup,
        software: Option<&str>,
        makernotes: bool,
    ) -> PairingPlan {
        let mut facts = vec![file_fact(
            &pair.raw,
            looklab_wasm::pairing::FileKindView::Raw,
            None,
            true,
        )];
        facts.extend(pair.jpegs.iter().map(|name| {
            file_fact(
                name,
                looklab_wasm::pairing::FileKindView::Jpeg,
                software,
                makernotes,
            )
        }));
        PairingPlan {
            groups: vec![pair.clone()],
            unpaired: Vec::new(),
            facts,
        }
    }

    fn split(
        pair: &looklab_wasm::PairGroup,
        excluded: &HashSet<String>,
    ) -> (Vec<RenderFile>, Vec<FailureRow>) {
        split_renders(&plan_for(pair, None, true), pair, excluded)
    }

    #[test]
    fn an_unselected_monochrome_render_is_listed_and_left_out() {
        let pair = looklab_wasm::PairGroup {
            raw: "a.raf".to_owned(),
            jpegs: vec!["a-acros.jpg".to_owned(), "a-provia.jpg".to_owned()],
        };
        let excluded = HashSet::from(["a-acros.jpg".to_owned(), "b-acros.jpg".to_owned()]);
        let (usable, rows) = split(&pair, &excluded);
        assert_eq!(
            usable.iter().map(RenderFile::as_str).collect::<Vec<_>>(),
            vec!["a-provia.jpg"]
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "a-acros.jpg");

        let only_monochrome = looklab_wasm::PairGroup {
            raw: "b.raf".to_owned(),
            jpegs: vec!["b-acros.jpg".to_owned()],
        };
        let (usable, rows) = split(&only_monochrome, &excluded);
        assert!(usable.is_empty());
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn an_excluded_reading_forms_no_batch() {
        let mut reading = reading("a.raf", "fujifilm", "x-t5", "provia", 0);
        reading.exclusion = Some(FailureRow {
            name: "a.raf.jpg".to_owned(),
            message: "This JPEG has no camera settings. Use the original from the memory card."
                .to_owned(),
            kind: FailureKind::Resaved,
        });
        let set = BatchSet::from_readings(&[reading]);
        assert!(set.groups().is_empty());
    }

    #[test]
    fn editor_exports_and_re_saved_jpegs_leave_the_batch() {
        let pair = looklab_wasm::PairGroup {
            raw: "a.raf".to_owned(),
            jpegs: vec!["a.jpg".to_owned(), "b.jpg".to_owned()],
        };
        let plan = plan_for(
            &pair,
            Some("Adobe Photoshop Lightroom Classic 13.2 (Windows)"),
            true,
        );
        let (usable, rows) = split_renders(&plan, &pair, &HashSet::new());
        assert!(usable.is_empty());
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.kind == FailureKind::EditorExport));
        assert!(
            rows[0]
                .message
                .starts_with("Exported from Adobe Lightroom.")
        );

        let plan = plan_for(&pair, Some("iOS 17.5.1"), false);
        let (usable, rows) = split_renders(&plan, &pair, &HashSet::new());
        assert!(usable.is_empty());
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.kind == FailureKind::Resaved));
        assert_eq!(
            rows[0].message,
            "This JPEG has no camera settings. Use the original from the memory card."
        );
    }

    #[test]
    fn a_selected_monochrome_render_is_prepared() {
        let pair = looklab_wasm::PairGroup {
            raw: "a.raf".to_owned(),
            jpegs: vec!["a-acros.jpg".to_owned(), "a-provia.jpg".to_owned()],
        };
        let (usable, rows) = split(&pair, &HashSet::new());
        assert_eq!(
            usable.iter().map(RenderFile::as_str).collect::<Vec<_>>(),
            vec!["a-acros.jpg", "a-provia.jpg"]
        );
        assert!(rows.is_empty());
    }

    #[test]
    fn excluded_files_group_by_reason() {
        let row = |name: &str, message: &str| FailureRow {
            name: name.to_owned(),
            message: message.to_owned(),
            kind: FailureKind::Other,
        };
        let groups = group_failures(vec![
            row("a.jpg", MONOCHROME_UNSELECTED),
            row("b.jpg", "the JPEG file name is invalid"),
            row("c.jpg", MONOCHROME_UNSELECTED),
        ]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, MONOCHROME_UNSELECTED);
        assert_eq!(
            groups[0]
                .1
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a.jpg", "c.jpg"]
        );
        assert_eq!(groups[1].0, "the JPEG file name is invalid");
    }

    #[test]
    fn a_monochrome_batch_needs_its_opt_in_to_build_settings() {
        let settings = group_settings(DraftGroup {
            sim: "acros",
            monochrome: true,
            monochrome_opt_in: true,
            ..draft(false, false)
        })
        .expect("an opted-in B&W batch builds settings");
        assert_eq!(settings.render_class, RenderClass::Monochrome);
        assert_eq!(
            settings.monochrome_authorization,
            Some(MonochromeAuthorization::ModelDevelopment180Days)
        );

        let colour = group_settings(draft(false, false)).expect("a colour batch builds settings");
        assert_eq!(colour.render_class, RenderClass::Colour);
        assert_eq!(colour.monochrome_authorization, None);

        group_settings(DraftGroup {
            sim: "acros",
            monochrome: true,
            ..draft(false, false)
        })
        .expect_err("an unselected B&W batch cannot be signed");
    }

    #[test]
    fn malformed_tags_block_native_and_recipe_uploads() {
        assert!(group_settings(draft(false, true)).is_err());
    }

    #[test]
    fn malformed_tags_upload_as_a_user_declared_card() {
        let settings = group_settings(draft(true, true)).expect("card declaration is accepted");
        assert!(matches!(
            settings.intent,
            IntentChoice::Card(CardDeclaration::UserDeclared { .. })
        ));
    }

    #[test]
    fn controls_keep_their_source() {
        let reproduced = vec![
            ("color".to_owned(), 0),
            ("color_chrome_effect".to_owned(), 1),
        ];
        let settings = group_settings(DraftGroup {
            controls: "color=0\ncolor_chrome_effect=2\nshadow_tone=1",
            reproduced: &reproduced,
            ..draft(false, false)
        })
        .expect("settings");
        assert_eq!(settings.controls[0].source, SettingSource::Reproduced);
        assert_eq!(
            settings.controls[1].source,
            SettingSource::Declared,
            "an edited step is declared"
        );
        assert_eq!(
            settings.controls[2].source,
            SettingSource::Declared,
            "a control the makernotes did not supply is declared"
        );
    }

    #[test]
    fn a_restored_batch_still_marks_reproduced_controls() {
        let mut reading = reading("a.raf", "fujifilm", "x-s10", "provia", 0);
        reading.controls = vec![("color".to_owned(), 0), ("clarity".to_owned(), 0)];
        let group = ContributionGroup::from_reading(BatchId(1), &reading);
        let json = serde_json::to_string(&group).expect("json");
        let restored: ContributionGroup = serde_json::from_str(&json).expect("restore");
        let settings = group_settings_for(&restored, &[], 0, None).expect("settings");
        assert_eq!(settings.controls[0].source, SettingSource::Reproduced);
        assert_eq!(settings.controls[1].source, SettingSource::Reproduced);
    }

    #[test]
    fn changing_the_camera_discards_the_previous_camera_settings() {
        let mut set = BatchSet::from_groups(vec![ContributionGroup {
            camera_ready: true,
            blocked: Some("the site data could not be loaded".to_owned()),
            fields: GroupFields {
                body: "fujifilm/x-s10".to_owned(),
                sim: "provia".to_owned(),
                controls: "color=0".to_owned(),
                ..GroupFields::default()
            },
            reproduced: vec![("color".to_owned(), 0)],
            unmapped: vec!["grain".to_owned()],
            ..ContributionGroup::default()
        }]);
        let id = set.groups()[0].id;
        set.set_body(id, "fujifilm/x-t5".to_owned());
        let group = &set.groups()[0];
        assert_eq!(group.fields.body, "fujifilm/x-t5");
        assert!(!group.camera_ready);
        assert!(group.blocked.is_none());
        assert!(group.fields.sim.is_empty());
        assert!(group.fields.controls.is_empty());
        assert!(group.reproduced.is_empty());
        assert!(group.unmapped.is_empty());
    }

    #[test]
    fn a_new_camera_prefill_replaces_the_old_scope() {
        let mut group = ContributionGroup {
            fields: GroupFields {
                body: "fujifilm/x-s10".to_owned(),
                sim: "provia".to_owned(),
                controls: "color=0".to_owned(),
                ..GroupFields::default()
            },
            reproduced: vec![("color".to_owned(), 0)],
            ..ContributionGroup::default()
        };
        apply_site_prefill(
            &mut group,
            "fujifilm/x-t5",
            looklab_wasm::SettingsPrefill {
                firmware: "2.00".to_owned(),
                sim: Some("velvia".to_owned()),
                render_class: None,
                family: None,
                mono_filter: None,
                controls: vec![("color".to_owned(), 2)],
                unavailable: Vec::new(),
                unmapped: Vec::new(),
                monochrome: Vec::new(),
                dr_priority: None,
            },
        );
        assert_eq!(group.fields.body, "fujifilm/x-t5");
        assert_eq!(group.fields.firmware, "2.00");
        assert_eq!(group.fields.sim, "velvia");
        assert_eq!(group.fields.controls, "color=2");
        assert_eq!(group.reproduced, vec![("color".to_owned(), 2)]);
        assert!(group.camera_ready);
        assert!(group.blocked.is_none());
    }

    #[test]
    fn confirmations_are_only_approved_for_cameras_with_prepared_photos() {
        let envelopes = BTreeMap::from([
            ("fujifilm/x-t5".to_owned(), ()),
            ("fujifilm/x-s10".to_owned(), ()),
            ("sony/a7".to_owned(), ()),
        ]);
        let sending = BTreeSet::from(["fujifilm/x-s10".to_owned(), "fujifilm/x-t5".to_owned()]);
        let selected = confirmations_to_send(envelopes, &sending);
        assert_eq!(
            selected
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["fujifilm/x-s10", "fujifilm/x-t5"]
        );
    }

    #[test]
    fn an_unmapped_look_affecting_control_blocks_the_batch() {
        let unmapped = vec!["color_chrome_fx_blue".to_owned()];
        group_settings(DraftGroup {
            controls: "color=0",
            unmapped: &unmapped,
            ..draft(false, false)
        })
        .expect_err("the batch is blocked");
        let settings = group_settings(DraftGroup {
            controls: "color=0\ncolor_chrome_fx_blue=0",
            unmapped: &unmapped,
            ..draft(false, false)
        })
        .expect("a declared value unblocks it");
        assert_eq!(
            settings.controls[1].source,
            SettingSource::Declared,
            "{:?}",
            settings.controls[1]
        );
    }

    fn required_group(id: BatchId, unmapped: &[&str], controls: &str) -> ContributionGroup {
        let mut reading = reading("a.raf", "fujifilm", "x-s10", "provia", 0);
        reading.controls = Vec::new();
        let mut group = ContributionGroup::from_reading(id, &reading);
        group.fields.controls = controls.to_owned();
        group.unmapped = unmapped.iter().map(|key| (*key).to_owned()).collect();
        group
    }

    #[test]
    fn priority_mode_keeps_exact_evidence_and_never_declares_disabled_controls() {
        let ordinary = render_reading(
            "same.raf",
            "ordinary.jpg",
            "fujifilm",
            "x100vi",
            "provia",
            0,
            "1.00",
        );
        let mut priority = render_reading(
            "same.raf",
            "priority.jpg",
            "fujifilm",
            "x100vi",
            "provia",
            0,
            "1.00",
        );
        priority.dr_priority = Some(DrPriorityEvidence {
            selector: Some(1),
            auto_strength: Some(2),
            fixed_strength: None,
        });
        priority.unmapped.push("dynamic_range".to_owned());
        let mut other = priority.clone();
        other.render = RenderFile::new("other.jpg").unwrap();
        other.dr_priority.as_mut().unwrap().auto_strength = Some(1);
        let mut set = BatchSet::from_readings(&[ordinary, priority, other]);
        assert_eq!(set.groups().len(), 3);
        let priority_id = set.groups()[1].id;
        set.set_serial(priority_id, true);
        assert!(!set.get(priority_id).unwrap().serial_opt_in);
        let inputs = vec![
            "dynamic_range".to_owned(),
            "highlight_tone".to_owned(),
            "shadow_tone".to_owned(),
        ];
        let priority = set.get(priority_id).unwrap().dr_priority;
        assert!(
            group_settings(DraftGroup {
                dr_priority: priority,
                unmapped: &inputs,
                ..draft(false, false)
            })
            .is_ok()
        );
        assert!(
            group_settings(DraftGroup {
                unmapped: &inputs,
                ..draft(false, false)
            })
            .is_err()
        );
        assert!(
            group_settings(DraftGroup {
                dr_priority: priority,
                controls: "dynamic_range=0",
                ..draft(false, false)
            })
            .is_err()
        );
    }

    #[test]
    fn a_missing_required_value_blocks_the_process_step() {
        let set = BatchSet::from_groups(vec![required_group(
            BatchId(1),
            &["dynamic_range"],
            "color=0",
        )]);
        assert_eq!(
            missing_required_values(&set, None, false),
            vec![MissingRequired {
                batch: BatchId(1),
                fields: vec![MissingField {
                    key: "dynamic_range".to_owned(),
                    choices: String::new(),
                }],
                problems: Vec::new(),
            }]
        );
    }

    #[test]
    fn spatial_colour_gate_leaves_out_only_unsupported_renders() {
        let schema = looklab_schema::validate_control_schema(
            r#"
body: fujifilm/x100vi
epochs:
  - id: 1
    firmware: { from: "0", to: "1.31" }
    native_sims:
      - key: provia
        look: provia
        makernote: { tag: FilmMode, value: 0 }
    exposure_modes: [{ key: dr100 }]
    controls:
      - key: clarity
        type: int
        range: [-5, 5]
        step: 1
        default: 0
        look_affecting: false
        spatial: true
        tolerated: [0]
        makernote: { tag: Clarity, encoding: { scale: 1000 } }
      - key: grain
        type: enum
        values: [strong, weak, off]
        default: off
        look_affecting: false
        spatial: true
        tolerated: [off]
      - key: noise_reduction
        type: int
        range: [-4, 4]
        step: 1
        default: 0
        look_affecting: false
        spatial: true
        tolerated: any
    solve_plan: []
"#,
        )
        .unwrap();
        let catalog = x_m1_catalog(schema);
        let group = |id, clarity, grain, name| {
            let controls = format!("clarity={clarity}\ngrain={grain}\nnoise_reduction=-4");
            let mut group = required_group(BatchId(id), &[], &controls);
            group.fields.body = "fujifilm/x100vi".to_owned();
            group.fields.firmware = "1.31".to_owned();
            group.reproduced = vec![("clarity".to_owned(), clarity)];
            group.renders = vec![RenderFile::new(name).unwrap()];
            group
        };
        let bad = group(1, 3, 2, "a-clarity.jpg");
        let good = group(2, 0, 2, "a-provia.jpg");
        let grain = group(3, 0, 1, "a-grain.jpg");
        let mut set = BatchSet::from_groups(vec![bad.clone(), good, grain]);
        let missing = missing_required_values(&set, Some(&catalog), true);
        assert_eq!(
            missing.iter().map(|issue| issue.batch).collect::<Vec<_>>(),
            vec![BatchId(1), BatchId(3)]
        );
        assert!(missing[0].fields.is_empty());
        assert!(missing[0].problems[0].contains("Clarity 3 is a valid camera setting"));
        assert!(missing[1].problems[0].contains("Grain Weak"));
        // A historical draft already holding these prepared bytes still uses
        // the original required-setting gate, then reconciles server rejections.
        assert!(missing_required_values_for_prepared(&set, Some(&catalog), true).is_empty());
        set.leave_unresolved(&missing);
        assert!(missing_required_values(&set, Some(&catalog), true).is_empty());
        assert_eq!(set.sendable_count(), 1);
        assert!(set.get(BatchId(2)).unwrap().is_sent());
        assert_eq!(
            set.unresolved_rows()
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            vec!["a-clarity.jpg", "a-grain.jpg"]
        );
        let mut changed = bad;
        changed.fields.controls = "clarity=0\ngrain=2\nnoise_reduction=-4".to_owned();
        let set = BatchSet::from_groups(vec![changed]);
        assert_eq!(
            missing_required_values(&set, Some(&catalog), true),
            vec![missing[0].clone()]
        );
    }

    #[test]
    fn unresolved_exclusions_keep_other_rerenders_and_survive_a_draft() {
        let mut blocked = required_group(BatchId(1), &["dynamic_range"], "color=0");
        blocked.renders = vec![
            RenderFile::new("a-unknown.jpg").unwrap(),
            RenderFile::new("b-unknown.jpg").unwrap(),
        ];
        let mut good = required_group(BatchId(2), &[], "color=0");
        good.renders = vec![RenderFile::new("a-provia.jpg").unwrap()];
        let mut set = BatchSet::from_groups(vec![blocked, good]);
        let missing = missing_required_values(&set, None, false);
        set.leave_unresolved(&missing);
        assert_eq!(set.unresolved_counts(), (1, 2));
        assert_eq!(set.sendable_count(), 1);
        assert!(missing_required_values(&set, None, false).is_empty());

        let restored: Vec<ContributionGroup> =
            serde_json::from_str(&serde_json::to_string(set.groups()).unwrap()).unwrap();
        let mut set = BatchSet::from_groups(restored);
        assert_eq!(set.unresolved_counts(), (1, 2));
        let mut rows = set.unresolved_rows();
        assert_eq!(rows[0].name, "a-unknown.jpg");
        assert_eq!(rows[1].name, "b-unknown.jpg");
        assert!(rows.iter().all(|row| row.message.contains("Dynamic range")));
        assert!(rows.iter().all(|row| row.message != MONOCHROME_UNSELECTED));
        rows.push(FailureRow {
            name: "a-edited.jpg".to_owned(),
            message: "Edited export".to_owned(),
            kind: FailureKind::EditorExport,
        });
        let pairing = PairingPlan {
            groups: vec![
                looklab_wasm::PairGroup {
                    raw: "a.raf".to_owned(),
                    jpegs: vec![
                        "a-unknown.jpg".to_owned(),
                        "a-provia.jpg".to_owned(),
                        "a-edited.jpg".to_owned(),
                    ],
                },
                looklab_wasm::PairGroup {
                    raw: "b.raf".to_owned(),
                    jpegs: vec!["b-unknown.jpg".to_owned()],
                },
            ],
            unpaired: Vec::new(),
            facts: Vec::new(),
        };
        let filtered = without_excluded_renders(&pairing, &rows);
        assert_eq!(filtered.groups.len(), 1);
        assert_eq!(filtered.groups[0].jpegs, vec!["a-provia.jpg"]);
        set.restore_unresolved();
        assert_eq!(set.sendable_count(), 2);
        assert_eq!(missing_required_values(&set, None, false), missing);
        assert!(set.unresolved_rows().is_empty());
        rows.retain(|row| row.kind.is_render_exclusion());
        let restored_pairing = without_excluded_renders(&pairing, &rows);
        assert_eq!(restored_pairing.groups.len(), 2);
        assert_eq!(
            restored_pairing.groups[0].jpegs,
            vec!["a-unknown.jpg", "a-provia.jpg"]
        );
    }

    #[test]
    fn leaving_every_unresolved_batch_out_selects_no_photos() {
        let mut set =
            BatchSet::from_groups(vec![required_group(BatchId(1), &["dynamic_range"], "")]);
        let missing = missing_required_values(&set, None, false);
        set.leave_unresolved(&missing);
        assert_eq!(set.sendable_count(), 0);
        assert!(missing_required_values(&set, None, false).is_empty());
        assert!(validate_batch_sims(&set, None).is_ok());
        set.restore_unresolved();
        assert_eq!(missing_required_values(&set, None, false), missing);
    }

    #[test]
    fn unresolved_monochrome_exclusion_does_not_count_as_withheld_consent() {
        let mut group = required_group(BatchId(1), &["dynamic_range"], "");
        group.monochrome = vec![looklab_wasm::MonochromeRender {
            file: group.renders[0].as_str().to_owned(),
            sim: "acros".to_owned(),
        }];
        group.fields.monochrome_opt_in = true;
        let mut set = BatchSet::from_groups(vec![group]);
        let missing = missing_required_values(&set, None, false);
        set.leave_unresolved(&missing);
        assert_eq!(set.unresolved_counts(), (1, 1));
        assert_eq!(set.monochrome_tally(), MonochromeTally::default());
        set.restore_unresolved();
        assert_eq!(set.monochrome_tally().consent(), MonochromeConsent::All);
        assert_eq!(missing_required_values(&set, None, false), missing);
    }

    #[test]
    fn older_drafts_without_an_exclusion_still_include_their_batch() {
        let group: ContributionGroup =
            serde_json::from_str(r#"{"id":1,"renders":["a.jpg"]}"#).unwrap();
        assert!(group.is_sent());
    }

    #[test]
    fn declared_required_values_allow_the_process_step() {
        let set = BatchSet::from_groups(vec![required_group(
            BatchId(1),
            &["dynamic_range"],
            "color=0\ndynamic_range=1",
        )]);
        assert!(missing_required_values(&set, None, false).is_empty());
    }

    #[test]
    fn an_excluded_monochrome_batch_does_not_block_the_process_step() {
        let mut group = required_group(BatchId(1), &["dynamic_range"], "");
        group.monochrome = vec![looklab_wasm::MonochromeRender {
            file: group.renders[0].as_str().to_owned(),
            sim: "acros".to_owned(),
        }];
        let set = BatchSet::from_groups(vec![group]);
        assert!(missing_required_values(&set, None, false).is_empty());

        let mut included = set.groups()[0].clone();
        included.fields.monochrome_opt_in = true;
        let set = BatchSet::from_groups(vec![included]);
        assert_eq!(missing_required_values(&set, None, false).len(), 1);
    }

    fn x_m1_schema() -> looklab_schema::ControlSchema {
        let yaml = r#"
body: fujifilm/x-m1
epochs:
  - id: 1
    firmware: { from: "1.00", to: "1.50" }
    native_sims:
      - key: provia
        look: provia
        makernote: { tag: FilmMode, value: 0x0000 }
    exposure_modes:
      - key: dr100
    controls:
      - key: dynamic_range
        type: enum
        values: [dr100, dr200, dr400]
        default: dr100
        look_affecting: true
        affects: [tone, exposure]
      - key: white_balance
        type: enum
        values: [auto, custom, fine, shade, fluorescent_1, fluorescent_2, fluorescent_3, incandescent]
        default: auto
        look_affecting: true
        affects: [wb]
      - key: wb_shift_r
        type: int
        range: [-9, 9]
        step: 1
        default: 0
        look_affecting: true
        affects: [wb]
      - key: wb_shift_b
        type: int
        range: [-9, 9]
        step: 1
        default: 0
        look_affecting: true
        affects: [wb]
      - key: exposure_compensation
        type: decimal
        range: [-3.0, 3.0]
        step: 1/3
        default: 0.0
        affects: [exposure]
    solve_plan: []
"#;
        looklab_schema::validate_control_schema(yaml).expect("X-M1 schema")
    }

    fn x_m1_catalog(schema: looklab_schema::ControlSchema) -> GroupCatalog {
        GroupCatalog {
            index: looklab_publish::SiteIndex {
                format: "looklab-site/1".to_owned(),
                community_snapshot_version: 0,
                bodies: Vec::new(),
                manuals: Vec::new(),
                interfaces: Vec::new(),
                input_transforms: Vec::new(),
                looks: Vec::new(),
                scenes: Vec::new(),
                reports: Vec::new(),
                eligibility: Vec::new(),
                current: Vec::new(),
                bundles: Vec::new(),
                reference_preview: None,
            },
            schemas: vec![schema],
        }
    }

    #[test]
    fn enum_options_round_trip_their_indices() {
        let schema = x_m1_schema();
        let control = control_for(Some(&schema), "1.00", "dynamic_range").expect("control");
        let labels = ["DR100", "DR200", "DR400"];
        for (index, value) in control.values.iter().flatten().enumerate() {
            assert_eq!(enum_value_label(value.as_str()), labels[index]);
            assert!(step_allowed(control, index as i64));
            assert_eq!(
                control_step_from_text(control, &index.to_string()),
                Some(index as i64)
            );
        }
        assert!(!step_allowed(control, 3));
        assert!(!step_allowed(control, -1));
        assert_eq!(control_choices(control), "DR100, DR200, DR400");
    }

    #[test]
    fn decimal_thirds_round_trip() {
        let schema = x_m1_schema();
        let control = control_for(Some(&schema), "1.00", "exposure_compensation").expect("control");
        assert_eq!(control.steps(), -9..=9);
        for step in -9..=9 {
            let text = control_value_text(control, step);
            assert_eq!(
                control_step_from_text(control, &text),
                Some(step),
                "{step} shows as {text}"
            );
        }
        assert_eq!(control_value_text(control, 1), "0.333333");
        assert_eq!(control_value_text(control, -3), "-1");
        assert_eq!(control_value_text(control, 3), "1");
        assert_eq!(control_choices(control), "-3 to 3 in steps of 1/3");
    }

    #[test]
    fn negative_integer_range_round_trips() {
        let schema = x_m1_schema();
        let control = control_for(Some(&schema), "1.00", "wb_shift_r").expect("control");
        assert_eq!(control.steps(), -9..=9);
        for step in -9..=9 {
            assert_eq!(control_value_text(control, step), step.to_string());
            assert_eq!(
                control_step_from_text(control, &step.to_string()),
                Some(step)
            );
            assert!(step_allowed(control, step));
        }
        assert!(!step_allowed(control, 10));
        assert!(!step_allowed(control, -10));
    }

    #[test]
    fn control_and_enum_labels_use_menu_wording() {
        assert_eq!(control_label("wb_shift_r"), "WB shift R");
        assert_eq!(control_label("wb_shift_b"), "WB shift B");
        assert_eq!(control_label("dynamic_range"), "Dynamic range");
        assert_eq!(
            control_label("color_chrome_fx_blue"),
            "Color Chrome FX Blue"
        );
        assert_eq!(control_label("unknown_setting"), "Unknown setting");
        assert_eq!(enum_value_label("dr200"), "DR200");
        assert_eq!(enum_value_label("fluorescent_1"), "Fluorescent 1");
        assert_eq!(enum_value_label("auto"), "Auto");
    }

    #[test]
    fn an_out_of_range_declared_value_blocks_the_process_step() {
        let catalog = x_m1_catalog(x_m1_schema());
        let mut group = required_group(
            BatchId(1),
            &["dynamic_range"],
            "white_balance=0\ndynamic_range=200",
        );
        group.fields.body = "fujifilm/x-m1".to_owned();
        group.fields.firmware = "1.00".to_owned();
        let set = BatchSet::from_groups(vec![group]);
        assert_eq!(
            missing_required_values(&set, Some(&catalog), true),
            vec![MissingRequired {
                batch: BatchId(1),
                fields: vec![MissingField {
                    key: "dynamic_range".to_owned(),
                    choices: "DR100, DR200, DR400".to_owned(),
                }],
                problems: Vec::new(),
            }]
        );
        let error = group_settings_for(&set.groups()[0], &[], 0, Some(&catalog))
            .expect_err("the send check agrees");
        assert!(error.contains("dynamic_range (DR100, DR200, DR400)"));

        let mut reproduced = required_group(BatchId(2), &[], "dynamic_range=200");
        reproduced.fields.body = "fujifilm/x-m1".to_owned();
        reproduced.fields.firmware = "1.00".to_owned();
        let set = BatchSet::from_groups(vec![reproduced]);
        assert_eq!(
            missing_required_values(&set, Some(&catalog), true),
            vec![MissingRequired {
                batch: BatchId(2),
                fields: vec![MissingField {
                    key: "dynamic_range".to_owned(),
                    choices: "DR100, DR200, DR400".to_owned(),
                }],
                problems: Vec::new(),
            }]
        );
    }

    #[test]
    fn a_camera_ready_batch_without_a_loaded_schema_blocks_until_reload() {
        let mut group = required_group(BatchId(1), &[], "dynamic_range=1");
        group.fields.body = "fujifilm/x-m1".to_owned();
        group.fields.firmware = "1.00".to_owned();
        group.camera_ready = true;
        let set = BatchSet::from_groups(vec![group]);
        assert!(missing_required_values(&set, None, false).is_empty());
        let missing = missing_required_values(&set, None, true);
        assert_eq!(missing.len(), 1);
        assert!(
            missing[0]
                .problems
                .iter()
                .any(|problem| problem.contains("Reload the page"))
        );
    }

    #[test]
    fn a_camera_with_only_a_server_draft_reaches_the_process_step() {
        let schema = x_m1_schema();
        let mut catalog = x_m1_catalog(schema.clone());
        let body = schema.body.clone();
        catalog.index.manuals.push(looklab_publish::ManualSummary {
            id: body.clone(),
            make: "Fujifilm".to_owned(),
            model: "X-M1".to_owned(),
            introduced_year: None,
            source_count: 1,
            documented_controls: 4,
            confirmed_controls: 0,
            contradicted_controls: 0,
            preparation: Default::default(),
            artifact: looklab_publish::ManualArtifact {
                path: looklab_publish::SitePath::new("data/manuals/fujifilm/x-m1.json".to_owned())
                    .unwrap(),
                sha256: looklab_publish::ArtifactHash::of(b"manual"),
                bytes: 6,
            },
        });
        assert!(matches!(
            camera_schema_source(&catalog.index, "FUJIFILM", "X-M1"),
            Some(CameraSchemaSource::Draft(id)) if id == &body
        ));
        let mut group = required_group(
            BatchId(1),
            &["dynamic_range", "white_balance", "wb_shift_r", "wb_shift_b"],
            "dynamic_range=0\nwhite_balance=0\nwb_shift_r=0\nwb_shift_b=0",
        );
        group.fields.body = body.to_string();
        group.fields.firmware = "1.00".to_owned();
        let batches = BatchSet::from_groups(vec![group]);
        assert!(validate_batch_sims(&batches, None).is_err());
        assert!(missing_required_values(&batches, Some(&catalog), true).is_empty());
        validate_batch_sims(&batches, Some(&catalog)).expect("processing can start");
        let settings = group_settings_for(&batches.groups()[0], &[], 0, Some(&catalog)).unwrap();
        assert_eq!(settings.body, body.as_str());
        assert_eq!(settings.sim, "provia");
        assert_eq!(settings.community_snapshot_version, 0);
    }

    #[test]
    fn an_empty_draft_prepares_an_upload_without_inventing_settings() {
        let schema =
            looklab_schema::validate_control_schema("body: fujifilm/x-m1\nepochs: []\n").unwrap();
        let catalog = x_m1_catalog(schema);
        let mut group = required_group(BatchId(1), &[], "");
        group.fields.body = "fujifilm/x-m1".to_owned();
        group.fields.firmware = "4.00".to_owned();
        group.fields.sim.clear();
        let batches = BatchSet::from_groups(vec![group]);
        assert!(missing_required_values(&batches, Some(&catalog), true).is_empty());
        validate_batch_sims(&batches, Some(&catalog)).unwrap();
        let mut image = prepared_image();
        image.metadata.firmware = Some("1.00".to_owned());
        let settings =
            group_settings_for(&batches.groups()[0], &[image], 0, Some(&catalog)).unwrap();
        assert_eq!(settings.body, "fujifilm/x-m1");
        assert_eq!(settings.firmware, "1.00");
        assert_eq!(settings.sim, looklab_upload::SimSelection::UNRESOLVED_WIRE);
        assert!(settings.controls.is_empty());
    }

    #[test]
    fn bool_inputs_offer_a_choose_state_only_when_unreadable() {
        assert_eq!(
            bool_choices(true),
            vec![("", "Choose"), ("0", "Off"), ("1", "On")]
        );
        assert_eq!(bool_choices(false), vec![("0", "Off"), ("1", "On")]);
    }

    #[test]
    fn negative_decimal_text_keeps_its_sign() {
        let schema = x_m1_schema();
        let control = control_for(Some(&schema), "1.00", "exposure_compensation").expect("control");
        assert_eq!(control_step_from_text(control, "-0.333333"), Some(-1));
        assert_eq!(control_value_text(control, -1), "-0.333333");

        let mut half = control.clone();
        half.step = Some(looklab_schema::Rational::new(1, 2).expect("half step"));
        half.range = Some(looklab_schema::Range {
            min: looklab_schema::Rational::from_integer(-2),
            max: looklab_schema::Rational::from_integer(2),
        });
        assert_eq!(control_step_from_text(&half, "-0.5"), Some(-1));
        assert_eq!(control_value_text(&half, -1), "-0.5");
    }

    #[test]
    fn strict_control_validation_rejects_bad_lines_and_missing_reproduced_settings() {
        let schema = x_m1_schema();
        let reproduced = vec![("dynamic_range".to_owned(), 1)];
        let validation =
            validate_controls("dynamic_range", &[], &reproduced, Some(&schema), "1.00");
        assert!(
            validation
                .problems
                .iter()
                .any(|problem| problem.contains("expected key=step"))
        );
        assert!(
            validation
                .fields
                .iter()
                .any(|field| field.key == "dynamic_range")
        );

        let validation =
            validate_controls("not_a_control=0", &[], &reproduced, Some(&schema), "1.00");
        assert!(
            validation
                .problems
                .iter()
                .any(|problem| problem.contains("not a control"))
        );
        assert!(
            validation
                .fields
                .iter()
                .any(|field| field.key == "dynamic_range")
        );

        let validation =
            validate_controls("dynamic_range=200", &[], &reproduced, Some(&schema), "1.00");
        assert!(
            validation
                .fields
                .iter()
                .any(|field| field.key == "dynamic_range")
        );

        let validation = validate_controls(
            "dynamic_range=0\ndynamic_range=1",
            &[],
            &reproduced,
            Some(&schema),
            "1.00",
        );
        assert!(
            validation
                .problems
                .iter()
                .any(|problem| problem.contains("entered more than once"))
        );

        let validation =
            validate_controls("white_balance=0", &[], &reproduced, Some(&schema), "1.00");
        assert!(
            validation
                .fields
                .iter()
                .any(|field| field.key == "dynamic_range")
        );
    }

    #[test]
    fn a_restored_hand_chosen_body_is_loaded_for_its_schema() {
        let catalog = x_m1_catalog(x_m1_schema());
        let set = BatchSet::from_groups(vec![ContributionGroup {
            fields: GroupFields {
                body: "fujifilm/x-m1".to_owned(),
                ..GroupFields::default()
            },
            ..ContributionGroup::default()
        }]);
        assert_eq!(
            bodies_to_load(&[], &catalog.index, &set),
            vec![looklab_schema::BodyId::new("fujifilm/x-m1").expect("body id")]
        );
    }

    #[test]
    fn a_deleted_reproduced_setting_gets_a_row_to_focus() {
        let mut group = required_group(BatchId(1), &[], "white_balance=0");
        group.reproduced = vec![("dynamic_range".to_owned(), 1)];
        assert_eq!(setting_rows(&group), vec!["dynamic_range".to_owned()]);
        group.fields.controls.push_str("\ndynamic_range=1");
        assert!(setting_rows(&group).is_empty());
    }

    #[test]
    fn the_send_check_rejects_unknown_and_malformed_settings() {
        let catalog = x_m1_catalog(x_m1_schema());
        let mut group = required_group(BatchId(1), &[], "white_balance=0\nnot_a_control=0");
        group.fields.body = "fujifilm/x-m1".to_owned();
        group.fields.firmware = "1.00".to_owned();
        let error = group_settings_for(&group, &[], 0, Some(&catalog))
            .expect_err("unknown control is rejected");
        assert!(error.contains("not a control"));

        let mut group = required_group(BatchId(1), &[], "white_balance");
        group.fields.body = "fujifilm/x-m1".to_owned();
        group.fields.firmware = "1.00".to_owned();
        let error = group_settings_for(&group, &[], 0, Some(&catalog))
            .expect_err("malformed line is rejected");
        assert!(error.contains("expected key=step"));
    }

    #[test]
    fn a_large_selection_is_chunked_at_the_upload_limit() {
        let readings = (0..101)
            .map(|index| reading(&format!("a{index}.raf"), "fujifilm", "x-t5", "provia", 0))
            .collect::<Vec<_>>();
        let set = BatchSet::from_readings(&readings);
        assert_eq!(set.groups().len(), 2);
        assert_eq!(set.groups()[0].renders.len(), DEFAULT_MAX_IMAGES);
        assert_eq!(set.groups()[1].renders.len(), 1);
    }

    #[test]
    fn re_renders_of_one_raw_that_exceed_the_image_limit_still_form_bounded_batches() {
        let readings = (0..125)
            .map(|index| {
                render_reading(
                    "one.raf",
                    &format!("render-{index}.jpg"),
                    "fujifilm",
                    "x-t5",
                    "provia",
                    0,
                    "1.00",
                )
            })
            .collect::<Vec<_>>();
        let set = BatchSet::from_readings(&readings);
        assert_eq!(
            set.groups()
                .iter()
                .map(|group| group.renders.len())
                .collect::<Vec<_>>(),
            vec![100, 25]
        );
        assert!(set.groups().iter().all(|group| group.raws == ["one.raf"]));
    }

    #[test]
    fn unselected_bw_batches_do_not_count_as_sendable() {
        let mut readings = (0..64)
            .map(|index| {
                reading(
                    &format!("a{index}.raf"),
                    "fujifilm",
                    "x-t5",
                    "provia",
                    index as i64,
                )
            })
            .collect::<Vec<_>>();
        let mut bw = reading("bw.raf", "fujifilm", "x-t5", "acros", 0);
        bw.monochrome = vec![looklab_wasm::MonochromeRender {
            file: "bw.raf.jpg".to_owned(),
            sim: "acros".to_owned(),
        }];
        readings.push(bw);
        let set = BatchSet::from_readings(&readings);
        assert_eq!(set.groups().len(), 65);
        assert_eq!(set.sendable_count(), 64);
    }

    #[test]
    fn chunk_edits_and_serial_opt_in_reach_every_chunk() {
        let readings = (0..101)
            .map(|index| reading(&format!("a{index}.raf"), "fujifilm", "x-t5", "provia", 0))
            .collect::<Vec<_>>();
        let mut set = BatchSet::from_readings(&readings);
        let first = set.groups()[0].id;
        set.set_serial(first, true);
        set.update(first, |group| {
            group.fields.controls = "color=1".to_owned();
        });
        assert!(set.groups().iter().all(|group| group.serial_opt_in));
        assert!(
            set.groups()
                .iter()
                .all(|group| group.fields.controls == "color=1")
        );
    }

    #[test]
    fn a_re_render_group_is_not_split_between_batches() {
        let mut readings = (0..99)
            .map(|index| reading(&format!("a{index}.raf"), "fujifilm", "x-t5", "provia", 0))
            .collect::<Vec<_>>();
        for render in ["a99.jpg", "b99.jpg", "c99.jpg"] {
            readings.push(render_reading(
                "a99.raf", render, "fujifilm", "x-t5", "provia", 0, "1.00",
            ));
        }
        let set = BatchSet::from_readings(&readings);
        assert_eq!(set.groups().len(), 2);
        assert_eq!(set.groups()[0].renders.len(), 99);
        assert_eq!(set.groups()[1].renders.len(), 3);
        assert!(
            set.groups()[1]
                .renders
                .iter()
                .all(|render| render.as_str().ends_with("99.jpg"))
        );
    }

    #[test]
    fn mixed_cameras_looks_and_settings_get_their_own_batch() {
        let readings = vec![
            reading("a.raf", "fujifilm", "x-t5", "provia", 0),
            reading("b.raf", "fujifilm", "x-t5", "provia", 0),
            reading("c.raf", "fujifilm", "x-t5", "velvia", 0),
            reading("d.raf", "sony", "a7", "provia", 0),
            reading("e.raf", "fujifilm", "x-t5", "provia", 1),
        ];
        let set = BatchSet::from_readings(&readings);
        assert_eq!(set.groups().len(), 4);
        assert_eq!(
            set.groups()[0].raws,
            vec!["a.raf".to_owned(), "b.raf".to_owned()]
        );
        assert_eq!(set.groups()[0].fields.body, "fujifilm/x-t5");
        assert_eq!(set.groups()[0].fields.sim, "provia");
        assert_eq!(set.groups()[0].fields.controls, "color=0");
        assert_eq!(set.groups()[1].fields.sim, "velvia");
        assert_eq!(set.groups()[1].fields.controls, "color=0");
        assert_eq!(set.groups()[2].fields.body, "sony/a7");
        assert_eq!(set.groups()[3].fields.controls, "color=1");
        assert!(set.groups().iter().all(|group| !group.serial_opt_in));
    }

    #[test]
    fn a_shared_raw_batches_by_each_renders_sim_settings_and_firmware() {
        let readings = vec![
            render_reading(
                "DSCF0100.RAF",
                "DSCF0100.JPG",
                "fujifilm",
                "x-t4",
                "provia",
                0,
                "1.00",
            ),
            render_reading(
                "DSCF0100.RAF",
                "RENDER-VELVIA.JPG",
                "fujifilm",
                "x-t4",
                "velvia",
                0,
                "1.00",
            ),
            render_reading(
                "DSCF0100.RAF",
                "RENDER-PUNCHY.JPG",
                "fujifilm",
                "x-t4",
                "provia",
                2,
                "1.00",
            ),
            render_reading(
                "DSCF0100.RAF",
                "RENDER-FIRMWARE.JPG",
                "fujifilm",
                "x-t4",
                "provia",
                0,
                "1.10",
            ),
        ];
        let set = BatchSet::from_readings(&readings);

        assert_eq!(set.groups().len(), 4);
        for group in set.groups() {
            assert_eq!(group.raws, vec!["DSCF0100.RAF".to_owned()]);
            assert_eq!(group.renders.len(), 1);
        }
        assert_eq!(
            set.groups()
                .iter()
                .map(|group| group.fields.sim.as_str())
                .collect::<Vec<_>>(),
            vec!["provia", "velvia", "provia", "provia"]
        );
        assert_eq!(set.groups()[1].renders[0].as_str(), "RENDER-VELVIA.JPG");
        assert_eq!(set.groups()[2].fields.controls, "color=2");
        assert_eq!(set.groups()[3].fields.firmware, "1.10");
    }

    #[test]
    fn a_shared_raws_monochrome_render_forms_its_own_batch() {
        let mut acros = render_reading(
            "DSCF0101.RAF",
            "RENDER-ACROS.JPG",
            "fujifilm",
            "x-t4",
            "acros",
            0,
            "1.10",
        );
        acros.monochrome = vec![looklab_wasm::MonochromeRender {
            file: "RENDER-ACROS.JPG".to_owned(),
            sim: "acros".to_owned(),
        }];
        let readings = vec![
            render_reading(
                "DSCF0101.RAF",
                "DSCF0101.JPG",
                "fujifilm",
                "x-t4",
                "provia",
                0,
                "1.10",
            ),
            render_reading(
                "DSCF0101.RAF",
                "RENDER-VELVIA.JPG",
                "fujifilm",
                "x-t4",
                "velvia",
                0,
                "1.10",
            ),
            acros,
        ];
        let set = BatchSet::from_readings(&readings);
        let pair = looklab_wasm::PairGroup {
            raw: "DSCF0101.RAF".to_owned(),
            jpegs: vec![
                "DSCF0101.JPG".to_owned(),
                "RENDER-VELVIA.JPG".to_owned(),
                "RENDER-ACROS.JPG".to_owned(),
            ],
        };
        let (usable, rows) = split(&pair, &HashSet::from(["RENDER-ACROS.JPG".to_owned()]));

        assert_eq!(
            usable.iter().map(RenderFile::as_str).collect::<Vec<_>>(),
            vec!["DSCF0101.JPG", "RENDER-VELVIA.JPG"]
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "RENDER-ACROS.JPG");
        assert_eq!(set.groups().len(), 3);
        let acros_batch = set
            .groups()
            .iter()
            .find(|group| group.fields.sim == "acros")
            .expect("the B&W render has its own batch");
        assert!(acros_batch.is_monochrome());
        assert_eq!(acros_batch.monochrome.len(), 1);
        assert!(
            set.groups()
                .iter()
                .filter(|group| group.fields.sim != "acros")
                .all(|group| !group.is_monochrome())
        );
    }

    #[test]
    fn a_selected_bw_batch_counts_its_deferred_renders() {
        let mut acros = render_reading(
            "DSCF0101.RAF",
            "RENDER-ACROS.JPG",
            "fujifilm",
            "x-t4",
            "acros",
            0,
            "1.10",
        );
        acros.monochrome = vec![looklab_wasm::MonochromeRender {
            file: "RENDER-ACROS.JPG".to_owned(),
            sim: "acros".to_owned(),
        }];
        let colour = render_reading(
            "DSCF0101.RAF",
            "DSCF0101.JPG",
            "fujifilm",
            "x-t4",
            "provia",
            0,
            "1.10",
        );
        let mut set = BatchSet::from_readings(&[colour, acros]);
        let acros_id = set
            .groups()
            .iter()
            .find(|group| group.fields.sim == "acros")
            .expect("B&W batch")
            .id;
        set.update(acros_id, |group| group.fields.monochrome_opt_in = true);
        let settings = group_settings_for(set.get(acros_id).unwrap(), &[], 0, None).unwrap();
        assert_eq!(settings.render_class, RenderClass::Monochrome);
        assert!(settings.monochrome_authorization.is_some());
    }

    #[test]
    fn serial_opt_in_starts_off_for_every_batch() {
        let mut set = BatchSet::from_readings(&[reading("a.raf", "fujifilm", "x-t5", "provia", 0)]);
        let id = set.groups()[0].id;
        set.set_serial(id, true);
        assert!(set.get(id).is_some_and(|group| group.serial_opt_in));
        set.finish();
        assert!(set.groups().is_empty());
        let next = BatchSet::from_readings(&[reading("a.raf", "fujifilm", "x-t5", "provia", 0)]);
        assert!(next.groups().iter().all(|group| !group.serial_opt_in));
    }

    #[test]
    fn a_stale_prefill_answer_is_dropped() {
        let mut ledger = PrefillLedger::default();
        let epoch = ledger.reset();
        let first = ledger.begin(epoch, "a.raf");
        let second = ledger.begin(epoch, "a.raf");
        assert!(!ledger.accept(&first), "a newer request supersedes it");
        assert!(ledger.accept(&second));
        let other = ledger.begin(epoch, "b.raf");
        assert!(ledger.accept(&other), "another file is unaffected");

        let stale = ledger.begin(epoch, "c.raf");
        let epoch = ledger.reset();
        assert!(!ledger.accept(&stale), "a new drop invalidates it");
        let old_epoch = ledger.begin(epoch - 1, "a.raf");
        assert!(!ledger.accept(&old_epoch));
        let fresh = ledger.begin(epoch, "a.raf");
        assert!(ledger.accept(&fresh), "the new drop still owns the file");
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let mut future = Box::pin(future);
        let mut context = Context::from_waker(std::task::Waker::noop());
        for _ in 0..10_000 {
            if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
        }
        panic!("the test future did not finish");
    }

    struct YieldOnce(bool);

    impl Future for YieldOnce {
        type Output = ();

        fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
            if self.0 {
                Poll::Ready(())
            } else {
                self.0 = true;
                context.waker().wake_by_ref();
                Poll::Pending
            }
        }
    }

    type LaneFutures = Vec<Pin<Box<dyn Future<Output = Vec<(usize, usize)>>>>>;

    #[test]
    fn the_pool_runs_lanes_concurrently_and_keeps_their_order() {
        let in_flight = Rc::new(RefCell::new((0_usize, 0_usize)));
        let mut lanes: LaneFutures = Vec::new();
        for lane in 0..3 {
            let counter = Rc::clone(&in_flight);
            lanes.push(Box::pin(async move {
                let mut out = Vec::new();
                for item in 0..2 {
                    {
                        let mut state = counter.borrow_mut();
                        state.0 += 1;
                        state.1 = state.1.max(state.0);
                    }
                    YieldOnce(false).await;
                    counter.borrow_mut().0 -= 1;
                    out.push((lane, item));
                }
                out
            }));
        }
        let collected = block_on(join_all(lanes));
        assert_eq!(in_flight.borrow().1, 3, "all three lanes were in flight");
        assert_eq!(
            collected,
            vec![
                vec![(0, 0), (0, 1)],
                vec![(1, 0), (1, 1)],
                vec![(2, 0), (2, 1)],
            ]
        );
    }
}
