// SPDX-License-Identifier: AGPL-3.0-or-later
//! Prepare root observations in an independently selected, immutable camera context.
//! No scored JPEG conditions a prediction; JPEG columns enter only the observed mean.

use std::collections::{BTreeMap, BTreeSet};

use looklab_color::Xyz;
use looklab_fit::ExposureGauge;
use looklab_model::realization::Settings;
use looklab_model::{Look, LookInput, ProbeId, checked_appearance, probes};
use looklab_schema::{
    Affects, ArtifactRole, BodyRealizationVersionId, BodyStateRecord, CalibrationVersionId,
    CaptureId, CellId, DependencyGeneration, DependencyKind, DependencyRef, DependencyTarget,
    Epoch, ExposureModeKey, FamilyTargetId, FirmwareId, ModelReport, ModelSubject, ModelVersionId,
    OutputEncoding, ProjectionUse, QualificationCapability, RealizationRevisionId, WbModeKey,
};
use looklab_server::ContributionId;
use looklab_server::model_store::{self, StoredReport};
use looklab_server::root_context::{self, RootBinding, RootBoundCase, RootSampleMembership};
use looklab_trust::Scope;
use looklab_upload::{BodyId, ManifestMetadata, RenderClass};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use crate::assessment::{self, PinnedModes};
use crate::body::{BodyResources, DataDir, TransformDir};
use crate::config::WorkerConfig;
use crate::db::{
    self, ContributionIntent, ContributionRow, ContributionStatus, ImageOutcome, ImageRow,
};
use crate::model_assessment::artifacts;
use crate::model_assessment::evidence::cell_for_input;
use crate::model_assessment::predict::{ExactModel, Nuisance, observed_ucs, output_space};
use crate::pool::{self, EvidenceScope, PhysicalContext};
use crate::refit::{GaugeConvention, ReleaseRecord, ReleaseTarget};

// The v1 root-neighbourhood rule: same tolerances as the legacy measurement,
// but applied after frozen body correction, never a candidate transform.
const MAX_OBSERVATION_SAMPLES: usize = 4_000;
const MIN_PROBE_SAMPLES: usize = 3;
const EXPOSURE_TOLERANCE: f64 = 0.15;
const CHROMA_TOLERANCE: f64 = 2.5;
const HUE_TOLERANCE_DEGREES: f64 = 4.0;

// These reasons are intentionally safe aggregate categories. Do not propagate
// artifact errors, capture ids, row digests or filesystem paths to preflight.
type Preparation<T> = Result<T, &'static str>;

pub(crate) async fn prepare(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    contribution_id: &ContributionId,
    scope: &Scope,
) -> crate::error::Result<()> {
    let reason = match build_binding(db_pool, config, contribution_id, scope).await {
        Ok(binding) => match root_context::prepare_binding(db_pool, &binding).await {
            Ok(_) => return Ok(()),
            Err(looklab_server::admin::AdminError::Conflict) => "context changed before storage",
            Err(error) => return Err(error.into()),
        },
        Err(reason) => reason,
    };
    let code = reason
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
        .to_ascii_lowercase();
    root_context::mark_preparation_unavailable(db_pool, contribution_id, scope, &code).await?;
    Ok(())
}

/// Gauge identities use named WB modes, not component-local numerical slots.
pub(crate) fn wb_reference(body: &BodyId, wb_mode: &WbModeKey) -> String {
    serde_json::to_string(&(body, wb_mode)).expect("serializable gauge identity")
}

#[derive(Deserialize)]
struct GaugeInventory {
    wb: BTreeMap<u32, WbModeKey>,
}

#[derive(Deserialize)]
struct FrozenGauge {
    designated: BodyId,
    wb_mode: u32,
    inventory: GaugeInventory,
    gauge: f64,
    convention: GaugeConvention,
}

fn read_gauge(config: &WorkerConfig, state: &BodyStateRecord) -> Result<FrozenGauge, String> {
    let gauge: FrozenGauge = serde_json::from_slice(&artifacts::read_binding(
        config,
        &state.pins.gauge,
        ArtifactRole::Gauge,
    )?)
    .map_err(|error| error.to_string())?;
    if gauge.convention != GaugeConvention::Relative || !gauge.gauge.is_finite() {
        return Err("calibration does not have a relative exposure gauge".to_owned());
    }
    if !gauge.inventory.wb.contains_key(&gauge.wb_mode) {
        return Err("calibration does not have a named WB reference".to_owned());
    }
    Ok(gauge)
}

impl FrozenGauge {
    fn wb_reference(&self) -> String {
        wb_reference(&self.designated, &self.inventory.wb[&self.wb_mode])
    }
}

/// Read an operand's exact immutable calibration, not the latest designation.
pub(crate) async fn saved_wb_reference(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    target: &FamilyTargetId,
    record: &ReleaseRecord,
) -> Result<String, String> {
    let mut conn = db_pool.acquire().await.map_err(|e| e.to_string())?;
    let pin = model_store::family_calibration_pin(&mut conn, target)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "family release has no immutable calibration pin".to_owned())?;
    let gauge = calibration_gauge(&mut conn, config, pin, target).await?;
    if record.version != target.version.get()
        || record.gauge_convention != GaugeConvention::Relative
        || record.gauge != gauge.gauge
        || record.target != ReleaseTarget::Fitted
    {
        return Err("release and calibration exposure frames are incompatible".to_owned());
    }
    Ok(gauge.wb_reference())
}

async fn calibration_gauge(
    conn: &mut SqliteConnection,
    config: &WorkerConfig,
    pin: CalibrationVersionId,
    target: &FamilyTargetId,
) -> Result<FrozenGauge, String> {
    let members = model_store::calibration_members(conn, pin)
        .await
        .map_err(|e| e.to_string())?;
    let member = members
        .iter()
        .find(|member| member.family == target.family)
        .ok_or_else(|| "calibration does not contain the family".to_owned())?;
    let body = &member.realization.body;
    let version = model_store::calibration_body_state(conn, pin, body)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "calibration lacks a body-state pin".to_owned())?;
    let state = model_store::body_state(conn, body, version)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "calibration body state not found".to_owned())?;
    read_gauge(config, &state)
}

struct Selected {
    candidate: BodyRealizationVersionId,
    report: StoredReport,
}

async fn selected_reports(
    conn: &mut SqliteConnection,
    subject: &ModelSubject,
) -> Preparation<Vec<Selected>> {
    let key = subject.key();
    let projections = model_store::current_projections(conn, &key, ProjectionUse::QualifiedMatch)
        .await
        .map_err(|_| "qualification selections unavailable")?;
    let mut reports = Vec::new();
    for projection in projections {
        if !projection.applicability.is_current()
            || !matches!(
                projection.capability,
                QualificationCapability::NativePrediction
                    | QualificationCapability::ControlsMatching
            )
        {
            continue;
        }
        let Some(selection) = model_store::qualified_selection(
            conn,
            &key,
            projection.capability,
            &projection.scope_key,
        )
        .await
        .map_err(|_| "qualification selection unavailable")?
        else {
            continue;
        };
        let (Some(ModelVersionId::BodyRealization { realization }), Some(id)) = (
            selection.projection.selected_candidate,
            selection.projection.selected_report,
        ) else {
            continue;
        };
        if !model_store::report_current(conn, &id)
            .await
            .map_err(|_| "qualification report unavailable")?
        {
            continue;
        }
        let report = model_store::report(conn, &id)
            .await
            .map_err(|_| "qualification report unavailable")?
            .ok_or("qualification report missing")?;
        reports.push(Selected {
            candidate: realization,
            report,
        });
    }
    reports.sort_by_key(|report| report.report.id);
    Ok(reports)
}

async fn build_binding(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    contribution_id: &ContributionId,
    scope: &Scope,
) -> Preparation<RootBinding> {
    let contribution = db::contribution(db_pool, contribution_id)
        .await
        .map_err(|_| "contribution unavailable")?;
    if contribution.status != ContributionStatus::Accepted
        || contribution.intent != ContributionIntent::Native
        || contribution.render_class != RenderClass::Colour
        || contribution.deferred_until.is_some()
    {
        return Err("contribution is not eligible native colour evidence");
    }
    let mut conn = db_pool
        .acquire()
        .await
        .map_err(|_| "database unavailable")?;
    let excluded: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM credential_evidence_exclusions WHERE credential_id = ?)",
    )
    .bind(contribution.credential.as_str())
    .fetch_one(&mut *conn)
    .await
    .map_err(|_| "identity eligibility unavailable")?;
    if excluded {
        return Err("contribution identity is excluded");
    }
    let (snapshot, hash) = db::published_snapshot_identity(&mut conn)
        .await
        .map_err(|_| "published schema unavailable")?
        .ok_or("no immutable published schema")?;
    let root = crate::body::verified_snapshot_root(config, snapshot, &hash)
        .map_err(|_| "published schema bytes unavailable")?;
    let resources = DataDir::new(root)
        .load(&contribution.body)
        .map_err(|_| "body schema unavailable")?;
    let (realization, family) = pool::realization_scope(&resources, &contribution)
        .map_err(|_| "native realization unavailable")?
        .ok_or("capture native realization is unknown")?;
    if !scope.covers(&family, &contribution.body) {
        return Err("root scope does not cover the capture family and body");
    }
    let epoch = resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == realization.epoch.get())
        .ok_or("capture epoch is unavailable")?;
    let (settings, unknown) = pool::model_settings(&contribution.settings, epoch)
        .map_err(|_| "recorded controls unavailable")?;
    if !unknown.is_empty()
        || epoch.controls.iter().any(|control| {
            (control.look_affecting
                || control.affects.contains(&Affects::Exposure)
                || control.affects.contains(&Affects::Wb))
                && settings.get(&control.key).is_none()
        })
    {
        return Err("capture has unknown or incomplete look controls");
    }
    let defaults = pool::defaults_match(
        epoch,
        &looklab_schema::LookId::new(family.as_str()).map_err(|_| "native family unavailable")?,
        &settings,
    );
    let subject = ModelSubject::BodyRealization { realization };
    let selected = selected_reports(&mut conn, &subject).await?;
    drop(conn);
    let rows = db::images(db_pool, contribution_id)
        .await
        .map_err(|_| "sample inventory unavailable")?;
    let candidates: BTreeSet<_> = selected
        .iter()
        .filter(|selected| {
            selected.report.report.capability == QualificationCapability::ControlsMatching
        })
        .filter(|selected| selected.candidate.target.family.as_str() == family.as_str())
        .map(|selected| selected.candidate.clone())
        .collect();
    if candidates.is_empty() {
        return Err("no selected unaided controls report");
    }
    let mut bound = None;
    let mut reason = "no applicable immutable camera context";
    for candidate in candidates {
        match bind_candidate(
            db_pool,
            config,
            &contribution,
            &rows,
            scope,
            &resources,
            epoch,
            &settings,
            defaults,
            snapshot,
            &candidate,
            &selected,
        )
        .await
        {
            Ok(binding) if bound.is_none() => bound = Some(binding),
            Ok(_) => return Err("multiple applicable camera contexts require resolution"),
            Err(error) => reason = error,
        }
    }
    bound.ok_or(reason)
}

async fn body_state(
    conn: &mut SqliteConnection,
    candidate: &BodyRealizationVersionId,
) -> Preparation<BodyStateRecord> {
    let revision =
        model_store::realization_revision(conn, &RealizationRevisionId::for_version(candidate))
            .await
            .map_err(|_| "realization revision unavailable")?
            .ok_or("realization revision missing")?;
    model_store::body_state(
        conn,
        &candidate.realization.body,
        revision.body_state_version,
    )
    .await
    .map_err(|_| "body state unavailable")?
    .ok_or("body state missing")
}

fn same_physical_pins(native: &BodyStateRecord, context: &BodyStateRecord) -> bool {
    native.body == context.body
        && native.pins.profile == context.pins.profile
        && native.pins.input_transform == context.pins.input_transform
        && native.pins.gauge == context.pins.gauge
        && (native.version == context.version
            || native.stage == looklab_schema::BodyStateStage::Native
                && context.stage == looklab_schema::BodyStateStage::Published
                && native.version < context.version)
}

#[expect(
    clippy::too_many_arguments,
    reason = "explicit independent evidence and context pins"
)]
async fn bind_candidate(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    contribution: &ContributionRow,
    rows: &[ImageRow],
    scope: &Scope,
    resources: &BodyResources,
    epoch: &Epoch,
    settings: &Settings,
    defaults: bool,
    snapshot: u64,
    candidate: &BodyRealizationVersionId,
    selected: &[Selected],
) -> Preparation<RootBinding> {
    let loaded = artifacts::load_realization(db_pool, config, candidate)
        .await
        .map_err(|_| "immutable realization artifacts unavailable")?;
    if !loaded.revision.selectable_candidate()
        || loaded.release.target != ReleaseTarget::Fitted
        || loaded.release.gauge_convention != GaugeConvention::Relative
    {
        return Err("selected realization has no applicable relative fitted context");
    }
    if !defaults && !loaded.model.has_control_response() {
        return Err("selected realization lacks fitted control response");
    }
    let mut conn = db_pool
        .acquire()
        .await
        .map_err(|_| "database unavailable")?;
    let state = body_state(&mut conn, candidate).await?;
    let schema = DependencyRef::required(
        DependencyKind::Schema,
        DependencyTarget::schema(&state.body, snapshot),
    );
    if !state.dependencies.contains(&schema) && !loaded.revision.dependencies.contains(&schema) {
        return Err("realization does not pin the verified published schema");
    }
    let family_calibration = model_store::family_calibration_pin(&mut conn, &candidate.target)
        .await
        .map_err(|_| "family calibration unavailable")?
        .ok_or("family calibration missing")?;
    let body_calibration =
        model_store::body_state_calibration(&mut conn, &state.body, state.version)
            .await
            .map_err(|_| "body calibration unavailable")?
            .ok_or("body calibration missing")?;
    let gauge = calibration_gauge(&mut conn, config, family_calibration, &candidate.target)
        .await
        .map_err(|_| "family calibration gauge unavailable")?;
    let body_gauge =
        read_gauge(config, &state).map_err(|_| "body calibration gauge unavailable")?;
    if gauge.gauge != body_gauge.gauge
        || gauge.gauge != loaded.release.gauge
        || gauge.wb_reference() != body_gauge.wb_reference()
    {
        return Err("realization and family calibration frames differ");
    }
    let profile = state
        .pins
        .profile
        .as_ref()
        .ok_or("calibration profile missing")?;
    let bytes = artifacts::read_binding(config, profile, ArtifactRole::CalibrationProfile)
        .map_err(|_| "calibration profile bytes unavailable")?;
    let transform = TransformDir::parse(
        std::str::from_utf8(&bytes).map_err(|_| "invalid calibration profile")?,
        std::path::Path::new("<pinned profile>"),
        &state.body,
    )
    .map_err(|_| "invalid calibration profile")?;
    if transform.version() != loaded.revision.input_transform_version
        || loaded.transform.version().get() != loaded.revision.input_transform_version
    {
        return Err("calibration transform versions differ");
    }
    let mut native_reports = Vec::new();
    let mut controls_reports = Vec::new();
    for selected in selected {
        if selected.candidate.target != candidate.target
            || selected.candidate.realization != candidate.realization
        {
            continue;
        }
        match selected.report.report.capability {
            QualificationCapability::NativePrediction => {
                let native = body_state(&mut conn, &selected.candidate).await?;
                if same_physical_pins(&native, &state) {
                    native_reports.push(selected);
                }
            }
            QualificationCapability::ControlsMatching if selected.candidate == *candidate => {
                controls_reports.push(selected)
            }
            _ => {}
        }
    }
    if native_reports.is_empty() {
        return Err("no compatible selected native prediction report");
    }
    if controls_reports.is_empty() {
        return Err("no compatible selected unaided controls report");
    }
    let mut dependency_refs = BTreeSet::new();
    dependency_refs.insert(schema);
    dependency_refs.extend(
        state
            .dependencies
            .iter()
            .chain(&loaded.revision.dependencies)
            .filter(|dependency| {
                matches!(
                    dependency.kind,
                    DependencyKind::Profile | DependencyKind::Transform | DependencyKind::Gauge
                )
            })
            .cloned(),
    );
    dependency_refs.insert(DependencyRef::required(
        DependencyKind::Contribution,
        DependencyTarget::new(contribution.id.as_str())
            .map_err(|_| "invalid contribution identity")?,
    ));
    dependency_refs.insert(DependencyRef::required(
        DependencyKind::IdentityResolution,
        DependencyTarget::new(contribution.credential.as_str())
            .map_err(|_| "invalid credential identity")?,
    ));
    dependency_refs.insert(DependencyRef::required(
        DependencyKind::FamilyVersion,
        DependencyTarget::family_version(&candidate.target),
    ));
    dependency_refs.insert(DependencyRef::required(
        DependencyKind::Standing,
        DependencyTarget::new(contribution.credential.as_str())
            .map_err(|_| "invalid standing identity")?,
    ));
    dependency_refs.insert(DependencyRef::required(
        DependencyKind::RealizationRevision,
        DependencyTarget::realization_revision(&loaded.revision.id),
    ));
    dependency_refs.insert(DependencyRef::required(
        DependencyKind::BodyState,
        DependencyTarget::body_state(&state.body, state.version),
    ));
    for pin in [family_calibration, body_calibration] {
        dependency_refs.insert(DependencyRef::required(
            DependencyKind::CalibrationVersion,
            DependencyTarget::calibration_version(pin),
        ));
    }
    // Bind the report and revision identities, not a mutable selection slot. The
    // final seeder approval rechecks current selection; later reads need no latest.
    for selected in native_reports.iter().chain(&controls_reports) {
        dependency_refs.insert(DependencyRef::required(
            DependencyKind::Report,
            DependencyTarget::report(&selected.report.id),
        ));
        dependency_refs.insert(DependencyRef::required(
            DependencyKind::RealizationRevision,
            DependencyTarget::realization_revision(&RealizationRevisionId::for_version(
                &selected.candidate,
            )),
        ));
    }
    for row in rows
        .iter()
        .filter(|row| row.duplicate_of.is_none() && row.status != Some(ImageOutcome::Quarantined))
    {
        dependency_refs.insert(DependencyRef::required(
            DependencyKind::Image,
            DependencyTarget::new(row.id.as_str()).map_err(|_| "invalid image identity")?,
        ));
    }
    let mut dependencies: Vec<DependencyGeneration> = model_store::observe_dependency_snapshot(
        &mut conn,
        &dependency_refs.into_iter().collect::<Vec<_>>(),
        crate::clock::now_unix(),
    )
    .await
    .map_err(|_| "binding dependencies unavailable")?;
    drop(conn);

    let native_settings = if defaults {
        settings.clone()
    } else {
        let mut defaults = Settings::new();
        for control in &epoch.controls {
            defaults.set(control.key.clone(), assessment::default_value(control));
        }
        defaults
    };
    let assessed_settings = assessment::setting_combination(settings, epoch);
    let native_assessed_settings = assessment::setting_combination(&native_settings, epoch);
    let exposure_mode = pool::exposure_mode_key(&resources.schema, epoch.id, settings)
        .map_err(|_| "capture exposure mode unavailable")?;
    let probe_set = probes::v1();
    let targets: Vec<_> = probe_set
        .probes
        .iter()
        .map(|probe| LookInput::new(probe.xyz))
        .collect();
    let mut cases: BTreeMap<String, MeasuredCase> = BTreeMap::new();
    let mut seen_blobs = BTreeSet::new();
    let mut capture_contexts = BTreeSet::new();
    for row in rows {
        if row.duplicate_of.is_some() || row.status == Some(ImageOutcome::Quarantined) {
            continue;
        }
        let metadata: ManifestMetadata =
            serde_json::from_str(&row.meta_json).map_err(|_| "capture metadata unavailable")?;
        if looklab_server::intake::Disposition::of(&metadata).excluded() {
            continue;
        }
        let physical = pool::physical_context_from_meta(contribution, epoch.id, &row.meta_json)
            .ok_or("capture firmware or white balance is unknown")?;
        if !pool::eligibility(
            epoch,
            &candidate.target.family,
            &state.body,
            Some(&physical),
            settings,
            &[],
            &EvidenceScope::Seed,
        )
        .is_eligible()
        {
            return Err("capture settings are not eligible native evidence");
        }
        let bytes = std::fs::read(db::blob_path(&config.blobs, &row.samples_hash))
            .map_err(|_| "sample blob unavailable")?;
        if <[u8; 32]>::from(Sha256::digest(&bytes)) != row.samples_hash {
            return Err("sample blob hash differs from its recorded hash");
        }
        if bytes.starts_with(&looklab_samples::PATCH_MAGIC) {
            continue;
        }
        if !matches!(
            row.status,
            Some(ImageOutcome::Accepted | ImageOutcome::DownWeighted)
        ) {
            return Err("capture is awaiting ordinary evidence eligibility");
        }
        let samples = looklab_samples::decode(&bytes)
            .map_err(|_| "sample blob is not valid ordinary evidence")?;
        if usize::try_from(row.n_samples).ok() != Some(samples.n()) {
            return Err("sample count differs from recorded count");
        }
        let space = output_space(samples.header().output_space);
        let encoding = artifacts::output_encoding(space);
        if encoding != loaded.output_encoding {
            return Err("capture output encoding is outside the vetted context");
        }
        let capture = capture_id(contribution, row, &samples)?;
        let capture =
            serde_json::to_string(&capture).map_err(|_| "capture identity unavailable")?;
        capture_contexts.insert((
            capture.clone(),
            physical.firmware.clone(),
            physical.wb_mode.clone(),
        ));
        if !seen_blobs.insert((capture.clone(), row.samples_hash)) {
            continue;
        }
        let native: Vec<_> = native_reports
            .iter()
            .copied()
            .filter(|selected| {
                report_point(
                    &selected.report.report,
                    epoch,
                    &candidate.target,
                    &physical,
                    &native_settings,
                    encoding,
                    false,
                )
            })
            .collect();
        let controls: Vec<_> = controls_reports
            .iter()
            .copied()
            .filter(|selected| {
                report_point(
                    &selected.report.report,
                    epoch,
                    &candidate.target,
                    &physical,
                    settings,
                    encoding,
                    true,
                )
            })
            .collect();
        if native.is_empty() || controls.is_empty() {
            return Err("capture settings, firmware or WB outside vetted report scope");
        }
        if !loaded.model.supports_firmware(&physical.firmware) {
            return Err("capture firmware is absent from the exact realization");
        }
        let matrix = transform
            .matrix_for(None, samples.header().wb_multipliers)
            .map_err(|_| "capture input transform unavailable")?
            .mul(&loaded.transform.delta().transform());
        let realization = loaded
            .model
            .realize(
                settings,
                &physical.firmware,
                &physical.wb_mode,
                &exposure_mode,
            )
            .map_err(|_| "capture settings unsupported by exact realization")?;
        // Resolve and pin an applicable report for each probe. Exact selection
        // order is the lexicographic immutable report id, never a score ranking.
        let eligible: Vec<_> = probe_set
            .probes
            .iter()
            .zip(&targets)
            .map(|(probe, input)| {
                if !strict_input(probe.xyz, input) {
                    return None;
                }
                let cell = cell_for_input(input)?;
                let native_report = native
                    .iter()
                    .find(|selected| report_cell(&selected.report.report, &cell))?;
                let controls_report = controls
                    .iter()
                    .find(|selected| report_cell(&selected.report.report, &cell))?;
                checked_appearance(&realization.look, probe.xyz).ok()?;
                Some((native_report.report.id, controls_report.report.id))
            })
            .collect();
        let mut matched: BTreeMap<usize, ImageMeasurement> = BTreeMap::new();
        let step = (samples.n() / MAX_OBSERVATION_SAMPLES).max(1);
        for index in (0..samples.n()).step_by(step) {
            let scene = loaded.model.corrected_scene(
                &realization,
                matrix,
                samples.in_rgb()[index].map(f64::from),
                Nuisance::default(),
            );
            if !scene.to_array().into_iter().all(f64::is_finite) {
                continue;
            }
            let input = LookInput::new(scene);
            if !strict_input(scene, &input) {
                continue;
            }
            let Some(cell) = cell_for_input(&input) else {
                continue;
            };
            let mut observed = None;
            let mut strict_domain = None;
            for (probe_index, target) in targets.iter().enumerate() {
                let Some((native_report, controls_report)) = eligible[probe_index] else {
                    continue;
                };
                if !neighbourhood(target, &input) {
                    continue;
                }
                if !native.iter().any(|selected| {
                    selected.report.id == native_report
                        && report_cell(&selected.report.report, &cell)
                }) || !controls.iter().any(|selected| {
                    selected.report.id == controls_report
                        && report_cell(&selected.report.report, &cell)
                }) {
                    continue;
                }
                if !*strict_domain
                    .get_or_insert_with(|| checked_appearance(&realization.look, scene).is_ok())
                {
                    break;
                }
                let observed = *observed
                    .get_or_insert_with(|| observed_ucs(&samples, index, space).to_array());
                if !observed.into_iter().all(f64::is_finite) {
                    return Err("capture contains nonfinite observations");
                }
                matched.entry(probe_index).or_default().add(index, observed);
            }
        }
        for (probe_index, image) in matched {
            let probe = &probe_set.probes[probe_index];
            let (native_report, controls_report) =
                eligible[probe_index].expect("matched eligible probe");
            let id = case_id(
                candidate,
                &capture,
                settings,
                &physical.firmware,
                &physical.wb_mode,
                &exposure_mode,
                encoding,
                &probe.id,
            )?;
            let assessed_cell = cell_for_input(&targets[probe_index])
                .ok_or("canonical probe domain unavailable")?;
            let case = cases.entry(id.clone()).or_insert_with(|| MeasuredCase {
                case: RootBoundCase {
                    case_id: id,
                    capture: capture.clone(),
                    probe: probe.id.clone(),
                    assessed_cell,
                    stimulus: probe.xyz.to_array(),
                    observed: [0.0; 3],
                    settings: settings.clone(),
                    assessed_settings: assessed_settings.clone(),
                    native_assessed_settings: native_assessed_settings.clone(),
                    firmware: physical.firmware.clone(),
                    wb_mode: physical.wb_mode.clone(),
                    exposure_mode: exposure_mode.clone(),
                    output_encoding: encoding,
                    native_report,
                    controls_report: Some(controls_report),
                    samples: Vec::new(),
                },
                sum: [0.; 3],
                rows: 0,
            });
            case.add_image(row, image);
        }
    }
    let cases: Vec<_> = cases
        .into_values()
        .filter_map(MeasuredCase::finish)
        .collect();
    if cases.is_empty() {
        return Err("no measured canonical probes in the vetted context");
    }
    let measured_contexts: BTreeSet<_> = cases
        .iter()
        .map(|case| {
            (
                case.capture.clone(),
                case.firmware.clone(),
                case.wb_mode.clone(),
            )
        })
        .collect();
    if measured_contexts != capture_contexts {
        return Err("a capture context has no measured canonical probes");
    }
    let used_images: BTreeSet<_> = cases
        .iter()
        .flat_map(|case| case.samples.iter().map(|sample| sample.image_id.as_str()))
        .collect();
    let used_reports: BTreeSet<_> = cases
        .iter()
        .flat_map(|case| std::iter::once(case.native_report).chain(case.controls_report))
        .collect();
    let used_revisions: BTreeSet<_> = native_reports
        .iter()
        .chain(&controls_reports)
        .filter(|selected| used_reports.contains(&selected.report.id))
        .map(|selected| RealizationRevisionId::for_version(&selected.candidate))
        .chain(std::iter::once(loaded.revision.id.clone()))
        .map(|revision| revision.as_str().to_owned())
        .collect();
    let used_report_ids: BTreeSet<_> = used_reports.iter().map(|id| id.to_hex()).collect();
    dependencies.retain(|entry| {
        let target = entry.dependency.target.as_str();
        match entry.dependency.kind {
            DependencyKind::Image => used_images.contains(target),
            DependencyKind::Report => used_report_ids.contains(target),
            DependencyKind::RealizationRevision => used_revisions.contains(target),
            _ => true,
        }
    });
    Ok(RootBinding {
        contribution_id: contribution.id.clone(),
        scope: Scope::new(scope.rules.clone()),
        realization: candidate.clone(),
        calibration: family_calibration,
        gauge: gauge.gauge,
        wb_reference: gauge.wb_reference(),
        cases,
        dependencies,
    })
}

fn report_point(
    report: &ModelReport,
    epoch: &Epoch,
    target: &FamilyTargetId,
    physical: &PhysicalContext,
    settings: &Settings,
    encoding: OutputEncoding,
    controls: bool,
) -> bool {
    let combination = assessment::setting_combination(settings, epoch);
    report.scope.output_encoding == encoding
        && report
            .scope
            .assessed_bodies
            .contains(&physical.firmware.body)
        && report.scope.exposure_cells.is_empty()
        && report.provenance.probe_set.as_str() == "v1"
        && (if controls {
            report.scope.assessed_domain.as_str() == "controls-held-out"
                && report
                    .provenance
                    .rule_revision
                    .supports_unaided_controls_matching()
        } else {
            report.scope.assessed_domain.as_str() == "native-held-out"
                && report.provenance.rule_revision.as_str() == assessment::NATIVE_PREDICTION_RULE
        })
        && report.scope.points.iter().any(|point| {
            (point.settings.is_empty() || point.settings == combination)
                && pool::point_matches(
                    point,
                    report.scope.defaults_assessed,
                    epoch,
                    &target.family,
                    &PinnedModes::default(),
                    Some(physical),
                    settings,
                )
        })
}

fn report_cell(report: &ModelReport, cell: &CellId) -> bool {
    report.supported_mask.contains(cell)
        && (report.scope.colour_cells.is_empty() || report.scope.colour_cells.contains(cell))
}

fn capture_id(
    contribution: &ContributionRow,
    row: &ImageRow,
    samples: &looklab_samples::SampleSet,
) -> Preparation<CaptureId> {
    Ok(match samples.header().rerender_group {
        Some(group) => CaptureId::Rerender {
            credential: *uuid::Uuid::parse_str(contribution.credential.as_str())
                .map_err(|_| "capture credential identity unavailable")?
                .as_bytes(),
            group: *group.as_bytes(),
        },
        None => CaptureId::Image(row.id.uuid_bytes()),
    })
}

fn neighbourhood(target: &LookInput, input: &LookInput) -> bool {
    (target.s - input.s).abs() <= EXPOSURE_TOLERANCE
        && (target.c_in - input.c_in).abs() <= CHROMA_TOLERANCE
        && (target.c_in <= 1.0 || {
            let delta = (target.h_in - input.h_in).abs() % 360.0;
            delta.min(360.0 - delta) <= HUE_TOLERANCE_DEGREES
        })
}

#[expect(
    clippy::too_many_arguments,
    reason = "canonical immutable case identity, without measurement data"
)]
fn case_id(
    candidate: &BodyRealizationVersionId,
    capture: &str,
    settings: &Settings,
    firmware: &FirmwareId,
    wb_mode: &WbModeKey,
    exposure_mode: &ExposureModeKey,
    encoding: OutputEncoding,
    probe: &ProbeId,
) -> Preparation<String> {
    let bytes = serde_json::to_vec(&(
        candidate,
        capture,
        settings,
        firmware,
        wb_mode,
        exposure_mode,
        encoding,
        probe,
    ))
    .map_err(|_| "capture context identity unavailable")?;
    Ok(db::hex(&Sha256::digest(&bytes)))
}

#[derive(Default)]
struct ImageMeasurement {
    indices: Vec<usize>,
    sum: [f64; 3],
}
impl ImageMeasurement {
    fn add(&mut self, index: usize, observed: [f64; 3]) {
        self.indices.push(index);
        for (sum, value) in self.sum.iter_mut().zip(observed) {
            *sum += value;
        }
    }
}
struct MeasuredCase {
    case: RootBoundCase,
    sum: [f64; 3],
    rows: usize,
}
impl MeasuredCase {
    fn add_image(&mut self, row: &ImageRow, image: ImageMeasurement) {
        for (sum, value) in self.sum.iter_mut().zip(image.sum) {
            *sum += value;
        }
        self.rows += image.indices.len();
        let rows = image.indices.len();
        let mut digest = Sha256::new();
        digest.update(b"root-probe-membership/v1\0");
        for index in image.indices {
            digest.update((index as u64).to_le_bytes());
        }
        self.case.samples.push(RootSampleMembership {
            image_id: row.id.as_str(),
            blob_hash: db::hex(&row.samples_hash),
            row_digest: db::hex(&digest.finalize()),
            rows,
        });
    }
    fn finish(mut self) -> Option<RootBoundCase> {
        if self.rows < MIN_PROBE_SAMPLES {
            return None;
        }
        self.case
            .samples
            .sort_by(|a, b| a.image_id.cmp(&b.image_id));
        self.case.observed = self.sum.map(|sum| sum / self.rows as f64);
        Some(self.case)
    }
}

/// Only immutable realization/calibration pins are resolved here; the root
/// observation and its already-corrected XYZ are never remeasured.
pub(crate) struct BoundRenderer<'a> {
    binding: &'a RootBinding,
    model: ExactModel,
    encoding: OutputEncoding,
}

pub(crate) async fn load_bound_renderer<'a>(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    binding: &'a RootBinding,
) -> Result<BoundRenderer<'a>, String> {
    let loaded = artifacts::load_realization(db_pool, config, &binding.realization).await?;
    let mut conn = db_pool.acquire().await.map_err(|error| error.to_string())?;
    let gauge = calibration_gauge(
        &mut conn,
        config,
        binding.calibration,
        &binding.realization.target,
    )
    .await?;
    if loaded.release.target != ReleaseTarget::Fitted
        || loaded.release.gauge_convention != GaugeConvention::Relative
        || loaded.release.gauge != binding.gauge
        || gauge.gauge != binding.gauge
        || gauge.wb_reference() != binding.wb_reference
    {
        return Err("bound realization no longer resolves to its frozen gauges".to_owned());
    }
    Ok(BoundRenderer {
        binding,
        model: loaded.model,
        encoding: loaded.output_encoding,
    })
}

impl BoundRenderer<'_> {
    /// A whole-frame incompatibility is an outer error; a case-specific
    /// operator/appearance incompatibility remains a required missing case.
    pub(crate) fn render(
        &self,
        look: &Look,
        gauge: f64,
        reference: &str,
    ) -> Result<Vec<Result<[f64; 3], String>>, String> {
        let frame = bound_frame(self.binding, gauge, reference)?;
        Ok(self
            .binding
            .cases
            .iter()
            .map(|case| render_case(&self.model, self.encoding, case, look, frame))
            .collect())
    }
}

fn bound_frame(
    binding: &RootBinding,
    gauge: f64,
    reference: &str,
) -> Result<ExposureGauge, String> {
    let frame = ExposureGauge::between(gauge, binding.gauge);
    if !frame.delta_xi.is_finite() || reference != binding.wb_reference {
        return Err("incompatible_context_gauge".to_owned());
    }
    Ok(frame)
}

fn strict_input(scene: Xyz, input: &LookInput) -> bool {
    scene.to_array().into_iter().all(f64::is_finite)
        && input.xyz == scene
        && input.margin > 0.0
        && (looklab_trust::EXPOSURE_MIN..=looklab_trust::EXPOSURE_MAX).contains(&input.s)
}

fn render_case(
    model: &ExactModel,
    encoding: OutputEncoding,
    case: &RootBoundCase,
    look: &Look,
    frame: ExposureGauge,
) -> Result<[f64; 3], String> {
    if case.output_encoding != encoding {
        return Err("case output encoding differs from the frozen realization".to_owned());
    }
    if !model.supports_firmware(&case.firmware) {
        return Err("case firmware is absent from the frozen realization".to_owned());
    }
    if frame.delta_xi != 0.0 && !model.supports_exposure_reframe(&case.settings, &case.firmware)? {
        return Err("incompatible_context_gauge".to_owned());
    }
    let scene = frame.apply(Xyz::from_array(case.stimulus));
    if !scene.to_array().into_iter().all(f64::is_finite)
        || !strict_input(scene, &LookInput::new(scene))
    {
        return Err("case stimulus is outside the strict input domain".to_owned());
    }
    let realized = model.realize_look(
        look,
        &case.settings,
        &case.firmware,
        &case.wb_mode,
        &case.exposure_mode,
    )?;
    checked_appearance(&realized.look, scene).map_err(|error| error.to_string())?;
    let predicted = model.predict_scene(&realized, scene).to_array();
    if !predicted.into_iter().all(f64::is_finite) {
        return Err("case prediction not finite".to_owned());
    }
    Ok(predicted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_color::{Mat3, Rgb, RgbSpace, xyy::Illuminant};
    use looklab_model::{Tone, realization::*};
    use looklab_schema::{
        BodyRealizationId, ControlEpochId, ControlKey, EnumValue, ExposureModeOffset,
        FirmwareOffset, LookId, MatchParams, MatchParamsFormat, MatchRealizationParams, MatchStage,
        MatchTransform, ModelReportId, RealizationVersion, SettingCombination, SettingValue,
        SimKey, TargetVersion, WbModeOffset,
    };

    fn fixture(
        layer_feature: Option<u32>,
        firmware_shift: f64,
    ) -> (ExactModel, BodyRealizationVersionId, RootBoundCase, Mat3) {
        let firmware = FirmwareId::parse("test/body@1:1.00").unwrap();
        let wb_mode = WbModeKey::new("Custom").unwrap();
        let exposure_mode = ExposureModeKey::new("dr200").unwrap();
        let control = ControlKey::new("dynamic_range").unwrap();
        let dr100 = ControlValue::Enum(EnumValue::new("dr100").unwrap());
        let dr200 = ControlValue::Enum(EnumValue::new("dr200").unwrap());
        let settings = Settings::new().with(control.clone(), dr200.clone());
        let mut assessed_settings = SettingCombination::new();
        assessed_settings.insert(
            control.clone(),
            SettingValue::Enum(EnumValue::new("dr200").unwrap()),
        );
        let mut native_assessed_settings = SettingCombination::new();
        native_assessed_settings.insert(
            control.clone(),
            SettingValue::Enum(EnumValue::new("dr100").unwrap()),
        );
        let target = FamilyTargetId {
            family: LookId::new("sim").unwrap(),
            version: TargetVersion::new(1).unwrap(),
        };
        let realization = BodyRealizationVersionId {
            realization: BodyRealizationId {
                body: firmware.body.clone(),
                epoch: ControlEpochId::new(1),
                native_sim: SimKey::new("sim").unwrap(),
            },
            version: RealizationVersion::new(1).unwrap(),
            target: target.clone(),
        };
        let controls = layer_feature
            .into_iter()
            .map(|feature| {
                let mut delta = Delta::default();
                delta.add(LayerKind::Tone, feature, 0.4);
                ControlResponse {
                    key: control.clone(),
                    default: dr100.clone(),
                    affects: vec![Affect::Tone],
                    values: vec![ValueResponse {
                        value: dr200.clone(),
                        delta,
                    }],
                }
            })
            .collect();
        let crm = ControlResponseModel {
            body: firmware.body.clone(),
            epoch: 1,
            base_sim: realization.realization.native_sim.clone(),
            version: 1,
            controls,
            interactions: vec![],
            wb: WbEffect::default(),
            exposure: ExposureEffect {
                modes: vec![
                    ModeOffset {
                        control: control.clone(),
                        value: dr100,
                        ev: 0.0,
                    },
                    ModeOffset {
                        control,
                        value: dr200,
                        ev: 0.5,
                    },
                ],
                steps: vec![],
            },
            support: Support::default(),
        };
        let space = RgbSpace::Srgb;
        let r = space.rgb_linear_to_xyz(Rgb::from_array([1., 0., 0.]));
        let g = space.rgb_linear_to_xyz(Rgb::from_array([0., 1., 0.]));
        let b = space.rgb_linear_to_xyz(Rgb::from_array([0., 0., 1.]));
        let matrix = Mat3([[r.x, g.x, b.x], [r.y, g.y, b.y], [r.z, g.z, b.z]]);
        let mut look = Look::colorimetric();
        look.tone = Tone::spline(5.0, [3.0; looklab_model::basis::TONE_COEFS]).unwrap();
        let model = ExactModel::new(
            look,
            Some(crm),
            MatchParams {
                format: MatchParamsFormat::V1,
                stage: MatchStage::Published,
                body: firmware.body.clone(),
                transform: MatchTransform {
                    version: 1,
                    camera_to_xyz: matrix.0,
                    delta: [0.; 6],
                },
                exposure: vec![ExposureModeOffset {
                    mode: exposure_mode.clone(),
                    offset: 0.2,
                }],
                wb: vec![WbModeOffset {
                    mode: wb_mode.clone(),
                    r: 0.07,
                    b: -0.04,
                }],
            },
            MatchRealizationParams {
                format: MatchParamsFormat::V1,
                realization: realization.clone(),
                family: target,
                version: 1,
                control_response_version: 1,
                clip_k: 1.,
                firmware_not_estimated: Vec::new(),
                firmware_binding: None,
                firmware: vec![FirmwareOffset {
                    firmware: firmware.clone(),
                    t_shift: firmware_shift,
                    log_g_shift: 0.0,
                    state: None,
                }],
            },
            1.,
            space,
            1,
            1,
        )
        .unwrap();
        let scene = Illuminant::D65.xyz().scale(0.18);
        let probe = ProbeId::new("gray-s+0.00".to_owned());
        let capture = serde_json::to_string(&CaptureId::Image([1; 16])).unwrap();
        let case = RootBoundCase {
            case_id: case_id(
                &realization,
                &capture,
                &settings,
                &firmware,
                &wb_mode,
                &exposure_mode,
                OutputEncoding::Srgb,
                &probe,
            )
            .unwrap(),
            capture,
            probe,
            assessed_cell: cell_for_input(&LookInput::new(scene)).unwrap(),
            stimulus: scene.to_array(),
            observed: [40., 0., 0.],
            settings,
            assessed_settings,
            native_assessed_settings,
            firmware,
            wb_mode,
            exposure_mode,
            output_encoding: OutputEncoding::Srgb,
            native_report: ModelReportId::from_digest([1; 32]),
            controls_report: Some(ModelReportId::from_digest([2; 32])),
            samples: vec![],
        };
        (model, realization, case, matrix)
    }

    fn close(actual: [f64; 3], expected: [f64; 3]) {
        for (a, e) in actual.into_iter().zip(expected) {
            assert!((a - e).abs() < 1e-8, "actual {a}, expected {e}");
        }
    }

    #[test]
    fn frozen_root_cannot_substitute_zero_for_missing_firmware() {
        let (model, _, mut case, _) = fixture(None, 0.0);
        case.firmware.version = "99.99".parse().unwrap();
        assert!(
            render_case(
                &model,
                OutputEncoding::Srgb,
                &case,
                model.look(),
                ExposureGauge::new(0.0),
            )
            .is_err()
        );
    }

    #[test]
    fn frozen_camera_prediction_changes_only_with_family_look() {
        let (model, _, case, matrix) = fixture(Some(TONE_ANCHORED.start + 2), 0.2);
        let realization = model
            .realize(
                &case.settings,
                &case.firmware,
                &case.wb_mode,
                &case.exposure_mode,
            )
            .unwrap();
        let corrected = matrix.inverse().unwrap().mul_vec(case.stimulus);
        let raw = core::array::from_fn(|i| {
            corrected[i] / (realization.wb_gain[i] * libm::exp2(realization.exposure_ev))
        });
        let expected = model
            .predict_camera(&realization, matrix, raw, Nuisance::default())
            .0
            .to_array();
        let bound = render_case(
            &model,
            OutputEncoding::Srgb,
            &case,
            model.look(),
            ExposureGauge::new(0.),
        )
        .unwrap();
        close(bound, expected);

        let mut shifted = model.look().clone();
        let Tone::Spline { c0, .. } = &mut shifted.tone else {
            panic!("fixture uses a layered tone");
        };
        *c0 += 2.;
        let changed = model
            .realize_look(
                &shifted,
                &case.settings,
                &case.firmware,
                &case.wb_mode,
                &case.exposure_mode,
            )
            .unwrap();
        assert_eq!(changed.wb_gain, realization.wb_gain);
        assert_eq!(changed.exposure_ev, realization.exposure_ev);
        let rendered = render_case(
            &model,
            OutputEncoding::Srgb,
            &case,
            &shifted,
            ExposureGauge::new(0.),
        )
        .unwrap();
        let expected_changed = model
            .predict_camera(&changed, matrix, raw, Nuisance::default())
            .0
            .to_array();
        close(rendered, expected_changed);
        assert!((rendered[0] - bound[0]).abs() > 0.5);
    }

    #[test]
    fn relative_conversion_requires_identity_layer_operator_and_strict_domain() {
        let (model, candidate, case, _) = fixture(None, 0.);
        let realization = model
            .realize(
                &case.settings,
                &case.firmware,
                &case.wb_mode,
                &case.exposure_mode,
            )
            .unwrap();
        let expected = model
            .predict_scene(
                &realization,
                Xyz::from_array(case.stimulus).scale(libm::exp2(0.5)),
            )
            .to_array();
        let frame = ExposureGauge::between(-0.25, 0.25);
        let predicted =
            render_case(&model, OutputEncoding::Srgb, &case, model.look(), frame).unwrap();
        close(predicted, expected);
        assert!(
            render_case(
                &model,
                OutputEncoding::Srgb,
                &case,
                model.look(),
                ExposureGauge::new(6.1)
            )
            .is_err()
        );
        assert!(render_case(&model, OutputEncoding::AdobeRgb, &case, model.look(), frame).is_err());
        let reference = wb_reference(&case.firmware.body, &case.wb_mode);
        let binding = RootBinding {
            contribution_id: ContributionId::try_from("00000000-0000-0000-0000-000000000003")
                .unwrap(),
            scope: Scope::default(),
            realization: candidate,
            calibration: CalibrationVersionId::from_digest([1; 32]),
            gauge: 0.25,
            wb_reference: reference.clone(),
            cases: vec![case],
            dependencies: vec![],
        };
        let look = model.look().clone();
        let renderer = BoundRenderer {
            binding: &binding,
            model,
            encoding: OutputEncoding::Srgb,
        };
        close(
            renderer.render(&look, -0.25, &reference).unwrap()[0]
                .as_ref()
                .copied()
                .unwrap(),
            expected,
        );
        assert_eq!(
            renderer
                .render(&look, -0.25, "different WB reference")
                .unwrap_err(),
            "incompatible_context_gauge"
        );

        for (feature, firmware) in [
            (Some(TONE_ANCHORED.start + 2), 0.),
            (Some(0), 0.),
            (None, 0.2),
        ] {
            let (model, _, case, _) = fixture(feature, firmware);
            assert_eq!(
                render_case(&model, OutputEncoding::Srgb, &case, model.look(), frame).unwrap_err(),
                "incompatible_context_gauge"
            );
        }
    }

    #[test]
    fn repeated_render_rows_still_produce_one_capture_context_probe_mean() {
        let (_, candidate, case, _) = fixture(None, 0.);
        let same_case_id = case_id(
            &candidate,
            &case.capture,
            &case.settings,
            &case.firmware,
            &case.wb_mode,
            &case.exposure_mode,
            case.output_encoding,
            &case.probe,
        )
        .unwrap();
        let capture_id = case.case_id.clone();
        let contribution =
            ContributionId::try_from("00000000-0000-0000-0000-000000000001").unwrap();
        let mut expected = MeasuredCase {
            case,
            sum: [0.; 3],
            rows: 0,
        };
        for (image_id, hash, observation) in [
            (
                "00000000-0000-0000-0000-000000000002",
                [2; 32],
                [30., 4., 0.],
            ),
            (
                "00000000-0000-0000-0000-000000000003",
                [3; 32],
                [40., 2., 2.],
            ),
        ] {
            let row = ImageRow {
                id: db::ImageId::parse(image_id).unwrap(),
                contribution: contribution.clone(),
                samples_hash: hash,
                n_samples: 3,
                meta_json: String::new(),
                duplicate_of: None,
                status: Some(ImageOutcome::Accepted),
            };
            let mut image = ImageMeasurement::default();
            for index in 0..3 {
                image.add(index, observation);
            }
            expected.add_image(&row, image);
        }
        let observation = expected.finish().unwrap();
        assert_eq!(observation.case_id, capture_id);
        assert_eq!(capture_id, same_case_id);
        assert_eq!(observation.observed, [35., 3., 1.]);
        assert_eq!(
            observation
                .samples
                .iter()
                .map(|sample| sample.rows)
                .sum::<usize>(),
            6
        );
        assert_eq!(
            observation.samples[0].row_digest,
            observation.samples[1].row_digest
        );
    }
}
