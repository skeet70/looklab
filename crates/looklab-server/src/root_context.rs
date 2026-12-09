// SPDX-License-Identifier: AGPL-3.0-or-later
//! Private frozen scoring contexts and prospective root inventory.
use std::collections::BTreeSet;

use looklab_model::{ProbeId, realization::Settings};
use looklab_schema::{
    BodyRealizationVersionId, CalibrationVersionId, DependencyGeneration, ExposureModeKey,
    FirmwareId, ModelReportId, OutputEncoding, SettingCombination, WbModeKey,
};
use looklab_trust::{Scope, Standing};
use looklab_upload::{BodyId, LookSlug};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};

use crate::{
    ContributionId, CredentialId, RootAdmissionId,
    admin::{self, ActiveRootAdmission, AdminError},
    audit::{self, AuditKind},
    db::now_unix,
    model_store,
};

pub const LEGACY_METHOD: &str = "family-root/1";
pub const BOUND_METHOD: &str = "family-root/2-bound-context";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootBinding {
    #[serde(deserialize_with = "deserialize_contribution")]
    pub contribution_id: ContributionId,
    pub scope: Scope,
    pub realization: BodyRealizationVersionId,
    pub calibration: CalibrationVersionId,
    pub gauge: f64,
    pub wb_reference: String,
    pub cases: Vec<RootBoundCase>,
    pub dependencies: Vec<DependencyGeneration>,
}

fn deserialize_contribution<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ContributionId, D::Error> {
    ContributionId::try_from(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootBoundCase {
    pub case_id: String,
    pub capture: String,
    pub probe: ProbeId,
    pub assessed_cell: looklab_schema::CellId,
    pub stimulus: [f64; 3],
    pub observed: [f64; 3],
    pub settings: Settings,
    pub assessed_settings: SettingCombination,
    pub native_assessed_settings: SettingCombination,
    pub firmware: FirmwareId,
    pub wb_mode: WbModeKey,
    pub exposure_mode: ExposureModeKey,
    pub output_encoding: OutputEncoding,
    pub native_report: ModelReportId,
    pub controls_report: Option<ModelReportId>,
    pub samples: Vec<RootSampleMembership>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootSampleMembership {
    pub image_id: String,
    pub blob_hash: String,
    pub row_digest: String,
    pub rows: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct RootContextPreparation {
    pub contribution_id: ContributionId,
    pub scope: Scope,
    pub method: String,
    pub status: String,
    pub digest: Option<String>,
    pub case_count: usize,
    pub reason: Option<String>,
    pub pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct InventoryState {
    pub method: String,
    pub revision: i64,
}
impl InventoryState {
    pub fn is_bound(&self) -> bool {
        self.method == BOUND_METHOD
    }
}

#[derive(Debug, Clone)]
pub struct FamilyInventory {
    pub state: InventoryState,
    pub look: LookSlug,
    pub roots: Vec<InventoryRoot>,
    pub digest: String,
}

#[derive(Debug, Clone)]
pub struct InventoryRoot {
    pub admission: ActiveRootAdmission,
    pub binding: Option<RootBinding>,
    pub missing: Option<String>,
}

pub(crate) async fn inventory_state_conn(
    conn: &mut SqliteConnection,
) -> Result<InventoryState, AdminError> {
    Ok(
        sqlx::query_as("SELECT method, revision FROM root_inventory_state WHERE id=1")
            .fetch_one(conn)
            .await?,
    )
}
pub async fn inventory_state(db: &SqlitePool) -> Result<InventoryState, AdminError> {
    inventory_state_conn(&mut *db.acquire().await?).await
}

async fn numerical_generation(conn: &mut SqliteConnection) -> Result<i64, AdminError> {
    Ok(sqlx::query_scalar(
        "SELECT activated_generation FROM model_active_numerical_sources WHERE id=1",
    )
    .fetch_optional(conn)
    .await?
    .unwrap_or(0))
}

pub async fn authorize_transition(
    db: &SqlitePool,
    generation: u64,
    reason: &str,
) -> Result<(), AdminError> {
    let generation = i64::try_from(generation).map_err(|_| AdminError::Conflict)?;
    let reason = admin::normalize_reason(reason)?;
    let mut conn = admin::begin_write(db).await?;
    let result = async {
        let (method,authorized,stored_reason):(String,Option<i64>,Option<String>) = sqlx::query_as("SELECT method,authorized_generation,authorization_reason FROM root_inventory_state WHERE id=1").fetch_one(&mut *conn).await?;
        if authorized==Some(generation) && stored_reason.as_deref()==Some(reason.as_str()) {return Ok(());}
        if method!=LEGACY_METHOD || authorized.is_some() || numerical_generation(&mut conn).await?.checked_add(1)!=Some(generation) {return Err(AdminError::Conflict);}
        sqlx::query("UPDATE root_inventory_state SET authorized_generation=?,authorization_reason=? WHERE id=1").bind(generation).bind(&reason).execute(&mut *conn).await?;
        audit::insert(&mut conn, AuditKind::RootMethodAuthorized, &json!({"actor":"cli","generation":generation,"from":LEGACY_METHOD,"to":BOUND_METHOD,"reason":reason})).await?;
        Ok(())
    }.await;
    admin::finish(&mut conn, result).await
}

pub async fn activate_transition(db: &SqlitePool, generation: u64) -> Result<bool, AdminError> {
    let generation = i64::try_from(generation).map_err(|_| AdminError::Conflict)?;
    let mut conn = admin::begin_write(db).await?;
    let result = async {
        let (method,auth):(String,Option<i64>) = sqlx::query_as("SELECT method,authorized_generation FROM root_inventory_state WHERE id=1").fetch_one(&mut *conn).await?;
        let Some(auth) = auth.filter(|_|method==LEGACY_METHOD) else {return Ok(false);};
        let actual=numerical_generation(&mut conn).await?;
        if generation!=actual || actual>auth {return Err(AdminError::Conflict);}
        if actual<auth {return Ok(false);}
        let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM root_admissions WHERE revoked_at IS NULL)").fetch_one(&mut *conn).await?;
        if active { return Err(AdminError::Conflict); }
        sqlx::query("UPDATE root_inventory_state SET method=?, revision=revision+1, activated_generation=? WHERE id=1").bind(BOUND_METHOD).bind(generation).execute(&mut *conn).await?;
        let state = inventory_state_conn(&mut conn).await?;
        audit::insert(&mut conn, AuditKind::RootMethodActivated, &json!({"actor":"worker","generation":generation,"from":LEGACY_METHOD,"to":BOUND_METHOD,"inventory_revision":state.revision,"inventory":"empty","scope":"family","aggregation":"equal unique cases within probe, operand median and p95"})).await?;
        Ok(true)
    }.await;
    admin::finish(&mut conn, result).await
}

fn parse_binding(payload: &str) -> Result<RootBinding, AdminError> {
    serde_json::from_str(payload).map_err(|_| AdminError::Corrupt)
}
fn digest(revision: i64, payload: &str) -> String {
    let mut h = Sha256::new();
    h.update(BOUND_METHOD);
    h.update(revision.to_be_bytes());
    h.update(payload);
    format!("{:x}", h.finalize())
}
fn hex_digest(v: &str) -> bool {
    v.len() == 64
        && v.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn structurally_valid(binding: &RootBinding) -> bool {
    let mut case_ids = BTreeSet::new();
    let mut identities = BTreeSet::new();
    let has_membership = |kind, target: &str| {
        binding.dependencies.iter().any(|d| {
            d.dependency.required
                && d.dependency.kind == kind
                && d.dependency.target.as_str() == target
        })
    };
    let wb_reference = serde_json::from_str::<(BodyId, WbModeKey)>(&binding.wb_reference).ok();
    !binding.scope.is_empty()
        && binding.scope == Scope::new(binding.scope.rules.clone())
        && binding.gauge.is_finite()
        && wb_reference
            .and_then(|pair| serde_json::to_string(&pair).ok())
            .as_deref()
            == Some(binding.wb_reference.as_str())
        && !binding.cases.is_empty()
        && has_membership(
            looklab_schema::DependencyKind::Contribution,
            binding.contribution_id.as_str(),
        )
        && binding.cases.iter().all(|c| {
            let mut images = BTreeSet::new();
            !c.case_id.is_empty()
                && case_ids.insert(&c.case_id)
                && !c.capture.is_empty()
                && identities.insert(
                    json!([
                        c.capture,
                        c.probe,
                        c.firmware,
                        c.wb_mode,
                        c.exposure_mode,
                        c.output_encoding,
                        c.settings
                    ])
                    .to_string(),
                )
                && c.firmware.body == binding.realization.realization.body
                && c.firmware.epoch == binding.realization.realization.epoch
                && c.controls_report.is_some()
                && c.stimulus.iter().chain(&c.observed).all(|v| v.is_finite())
                && !c.samples.is_empty()
                && c.samples.iter().map(|s| s.rows).sum::<usize>() >= 3
                && c.samples.iter().all(|s| {
                    images.insert(&s.image_id)
                        && hex_digest(&s.blob_hash)
                        && hex_digest(&s.row_digest)
                        && s.rows > 0
                        && has_membership(looklab_schema::DependencyKind::Image, &s.image_id)
                })
        })
}

#[derive(sqlx::FromRow)]
struct EligibleContributionRow {
    status: String,
    body_id: String,
    intent: String,
    render_class: String,
    kind: String,
    sim_key: String,
    firmware_version: String,
    credential_id: String,
}

async fn binding_current(
    conn: &mut SqliteConnection,
    binding: &RootBinding,
    admission: bool,
) -> Result<bool, AdminError> {
    if !structurally_valid(binding) {
        return Ok(false);
    }
    let row: Option<EligibleContributionRow> = sqlx::query_as(
        "SELECT status,body_id,intent,render_class,kind,sim_key,firmware_version,credential_id
         FROM contributions c WHERE id=? AND deferred_until IS NULL
           AND NOT EXISTS (SELECT 1 FROM credential_evidence_exclusions e WHERE e.credential_id=c.credential_id)",
    )
    .bind(binding.contribution_id.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(EligibleContributionRow {
        status,
        body_id: body,
        intent,
        render_class: class,
        kind,
        sim_key: sim,
        firmware_version: firmware,
        credential_id: credential,
    }) = row
    else {
        return Ok(false);
    };
    if status != "accepted"
        || body != binding.realization.realization.body.as_str()
        || sim != binding.realization.realization.native_sim.as_str()
        || intent != "native"
        || class != "colour"
        || !matches!(kind.as_str(), "chart" | "gradient" | "pattern")
        || binding
            .cases
            .iter()
            .any(|c| c.firmware.version.as_str() != firmware)
    {
        return Ok(false);
    }
    let body = BodyId::new(&body).map_err(|_| AdminError::Corrupt)?;
    if binding.scope.rules.iter().any(|r| {
        r.body.as_ref().is_some_and(|b| b != &body)
            || r.look
                .as_ref()
                .is_some_and(|look| look.as_str() != binding.realization.target.family.as_str())
    }) {
        return Ok(false);
    }
    let credential = CredentialId::try_from(credential).map_err(|_| AdminError::Corrupt)?;
    let family = LookSlug::try_from(binding.realization.target.family.as_str())
        .map_err(|_| AdminError::Corrupt)?;
    let trust = admin::trust_state(conn).await?;
    let eligible = trust
        .credential(admin::trust_id(&credential)?)
        .is_some_and(|subject| {
            Standing::resolve(subject.tier, subject.scope.as_ref(), &family, &body) != Standing::New
        });
    if !eligible {
        return Ok(false);
    }
    if model_store::family_calibration_pin(conn, &binding.realization.target).await?
        != Some(binding.calibration)
    {
        return Ok(false);
    }
    let revision_id = looklab_schema::RealizationRevisionId::for_version(&binding.realization);
    let Some(revision) = model_store::realization_revision(conn, &revision_id).await? else {
        return Ok(false);
    };
    if revision.subject != binding.realization.realization
        || revision.version != binding.realization.version
        || revision.target != binding.realization.target
        || !revision.safety.accepted()
        || revision.artifacts.is_empty()
    {
        return Ok(false);
    }
    let Some(state) = model_store::body_state(
        conn,
        &binding.realization.realization.body,
        revision.body_state_version,
    )
    .await?
    else {
        return Ok(false);
    };
    for d in &binding.dependencies {
        use looklab_schema::DependencyKind as Kind;
        if !admission
            && d.dependency.kind == Kind::Standing
            && d.dependency.target.as_str() == credential.as_str()
        {
            continue;
        }
        let direct = matches!(
            d.dependency.kind,
            Kind::Contribution
                | Kind::Image
                | Kind::Standing
                | Kind::IdentityResolution
                | Kind::Credential
                | Kind::CaptureGroup
        );
        if admission || direct {
            if model_store::dependency_generation(conn, &d.dependency).await? != Some(d.generation)
            {
                return Ok(false);
            }
        } else {
            let revoked: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM model_revoked_dependencies WHERE kind=? AND target=?)",
            )
            .bind(d.dependency.kind.as_str())
            .bind(d.dependency.target.as_str())
            .fetch_one(&mut *conn)
            .await?;
            if revoked {
                return Ok(false);
            }
        }
    }
    let mut reports = std::collections::BTreeMap::new();
    for case in &binding.cases {
        use looklab_schema::{AssessmentOutcome, ModelVersionId, QualificationCapability};
        let case_settings: SettingCombination = serde_json::from_value(
            serde_json::to_value(&case.settings).map_err(|_| AdminError::Corrupt)?,
        )
        .map_err(|_| AdminError::Corrupt)?;
        if !case
            .assessed_settings
            .iter()
            .all(|(key, value)| case_settings.get(key) == Some(value))
            || !case
                .assessed_settings
                .iter()
                .map(|(key, _)| key)
                .eq(case.native_assessed_settings.iter().map(|(key, _)| key))
        {
            return Ok(false);
        }
        for (report, capability) in std::iter::once((
            &case.native_report,
            QualificationCapability::NativePrediction,
        ))
        .chain(
            case.controls_report
                .as_ref()
                .map(|r| (r, QualificationCapability::ControlsMatching)),
        ) {
            if !reports.contains_key(report) {
                let Some(stored) = model_store::report(conn, report).await? else {
                    return Ok(false);
                };
                let valid = if admission {
                    model_store::report_current(conn, report).await?
                } else {
                    model_store::report_applicable(conn, report).await?
                };
                if !valid {
                    return Ok(false);
                }
                if admission {
                    let subject = looklab_schema::SubjectKey::of(&stored.report.subject);
                    let selected = model_store::qualified_selection(
                        conn,
                        &subject,
                        capability,
                        &stored.report.scope.key(),
                    )
                    .await?;
                    if selected
                        .is_none_or(|s| s.projection.selected_report.as_ref() != Some(report))
                    {
                        return Ok(false);
                    }
                }
                reports.insert(*report, stored.report);
            }
            let report = &reports[report];
            if report.outcome != AssessmentOutcome::Pass
                || report.capability != capability
                || report.scope.output_encoding != case.output_encoding
                || !report.scope.assessed_bodies.contains(&body)
                || !report.scope.exposure_cells.is_empty()
                || report.provenance.probe_set.as_str() != "v1"
                || !report.supported_mask.contains(&case.assessed_cell)
                || (!report.scope.colour_cells.is_empty()
                    && !report.scope.colour_cells.contains(&case.assessed_cell))
            {
                return Ok(false);
            }
            let controls = capability == QualificationCapability::ControlsMatching;
            if controls {
                if !report
                    .provenance
                    .rule_revision
                    .supports_unaided_controls_matching()
                    || report.scope.assessed_domain.as_str() != "controls-held-out"
                {
                    return Ok(false);
                }
            } else if report.provenance.rule_revision.as_str() != "native-prediction/2"
                || report.scope.assessed_domain.as_str() != "native-held-out"
            {
                return Ok(false);
            }
            let ModelVersionId::BodyRealization {
                realization: report_realization,
            } = &report.candidate
            else {
                return Ok(false);
            };
            if report_realization != &binding.realization {
                if capability != QualificationCapability::NativePrediction
                    || report_realization.realization != binding.realization.realization
                    || report_realization.target != binding.realization.target
                {
                    return Ok(false);
                }
                let id = looklab_schema::RealizationRevisionId::for_version(report_realization);
                let Some(native) = model_store::realization_revision(conn, &id).await? else {
                    return Ok(false);
                };
                if native.input_transform_version != revision.input_transform_version
                    || !native.safety.accepted()
                {
                    return Ok(false);
                }
                let Some(native_state) = model_store::body_state(
                    conn,
                    &binding.realization.realization.body,
                    native.body_state_version,
                )
                .await?
                else {
                    return Ok(false);
                };
                if native_state.version != state.version
                    && !(native_state.version < state.version
                        && native_state.stage == looklab_schema::BodyStateStage::Native
                        && state.stage == looklab_schema::BodyStateStage::Published
                        && native_state.pins.profile == state.pins.profile
                        && native_state.pins.input_transform == state.pins.input_transform
                        && native_state.pins.gauge == state.pins.gauge)
                {
                    return Ok(false);
                }
            }
            if !report.scope.points.iter().any(|p| {
                p.firmware.as_ref() == Some(&case.firmware)
                    && p.wb_mode.as_ref() == Some(&case.wb_mode)
                    && if p.settings.is_empty() {
                        report.scope.defaults_assessed
                            && (!controls
                                || case.assessed_settings == case.native_assessed_settings)
                    } else if controls {
                        p.settings == case.assessed_settings
                    } else {
                        p.settings == case.native_assessed_settings
                    }
            }) {
                return Ok(false);
            }
        }
        for sample in &case.samples {
            let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM contribution_images WHERE id=? AND contribution_id=? AND lower(hex(samples_hash))=? AND n_samples>=? AND status IN ('accepted','down_weighted') AND duplicate_of IS NULL)")
                .bind(&sample.image_id).bind(binding.contribution_id.as_str()).bind(&sample.blob_hash).bind(i64::try_from(sample.rows).map_err(|_| AdminError::Corrupt)?).fetch_one(&mut *conn).await?;
            if !valid {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

async fn preparation_conn(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    scope: &Scope,
) -> Result<RootContextPreparation, AdminError> {
    let state = inventory_state_conn(conn).await?;
    let scope = Scope::new(scope.rules.clone());
    let scope_text = admin::scope_json(&scope)?;
    let pending: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM root_context_proposals WHERE contribution_id=? AND scope=?)",
    )
    .bind(contribution.as_str())
    .bind(&scope_text)
    .fetch_one(&mut *conn)
    .await?;
    let mut summary = RootContextPreparation {
        contribution_id: contribution.clone(),
        scope,
        method: state.method.clone(),
        status: if state.is_bound() {
            "awaiting_context"
        } else {
            "legacy"
        }
        .into(),
        digest: None,
        case_count: 0,
        reason: None,
        pending,
    };
    if !state.is_bound() {
        return Ok(summary);
    }
    let rows: Vec<(String,String)> = sqlx::query_as("SELECT digest,payload FROM root_context_bindings b WHERE contribution_id=? AND scope=? AND inventory_revision=? AND NOT EXISTS(SELECT 1 FROM root_context_admission_links l WHERE l.digest=b.digest) ORDER BY rowid DESC").bind(contribution.as_str()).bind(&scope_text).bind(state.revision).fetch_all(&mut *conn).await?;
    for (key, payload) in rows {
        let binding = parse_binding(&payload)?;
        if digest(state.revision, &payload) == key && binding_current(conn, &binding, true).await? {
            summary.status = "ready".into();
            summary.digest = Some(key);
            summary.case_count = binding.cases.len();
            return Ok(summary);
        }
    }
    summary.reason = sqlx::query_scalar(
        "SELECT reason FROM root_context_requests WHERE contribution_id=? AND scope=?",
    )
    .bind(contribution.as_str())
    .bind(&scope_text)
    .fetch_optional(&mut *conn)
    .await?
    .flatten()
    .or_else(|| Some("context_not_ready".into()));
    Ok(summary)
}
pub async fn preparation(
    db: &SqlitePool,
    contribution: &ContributionId,
    scope: &Scope,
) -> Result<RootContextPreparation, AdminError> {
    let mut tx = db.begin().await?;
    let result = preparation_conn(&mut tx, contribution, scope).await?;
    tx.commit().await?;
    Ok(result)
}

async fn enqueue_preparation(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    scope: &Scope,
) -> Result<(), AdminError> {
    let scope_text = admin::scope_json(scope)?;
    sqlx::query("INSERT INTO root_context_requests(contribution_id,scope) VALUES (?,?) ON CONFLICT DO NOTHING").bind(contribution.as_str()).bind(&scope_text).execute(&mut *conn).await?;
    let payload = json!({"contribution_id":contribution,"scope":scope}).to_string();
    let exists: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM jobs WHERE kind='root_context_prepare' AND payload=? AND status IN ('queued','running'))").bind(&payload).fetch_one(&mut *conn).await?;
    if !exists {
        crate::store::enqueue_job(
            conn,
            crate::store::JobKind::RootContextPrepare,
            &payload,
            now_unix(),
        )
        .await?;
    }
    Ok(())
}
pub async fn request_preparation(
    db: &SqlitePool,
    contribution: &ContributionId,
    scope: &Scope,
) -> Result<RootContextPreparation, AdminError> {
    let mut conn = admin::begin_write(db).await?;
    let result = async {
        let result = preparation_conn(&mut conn, contribution, scope).await?;
        if result.status == "awaiting_context" {
            enqueue_preparation(&mut conn, contribution, &result.scope).await?;
        }
        Ok(result)
    }
    .await;
    admin::finish(&mut conn, result).await
}
pub async fn mark_preparation_unavailable(
    db: &SqlitePool,
    contribution: &ContributionId,
    scope: &Scope,
    reason: &str,
) -> Result<(), AdminError> {
    let scope_text = admin::scope_json(&Scope::new(scope.rules.clone()))?;
    let reason = if !reason.is_empty()
        && reason.len() <= 80
        && reason.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
    {
        reason
    } else {
        "context_unavailable"
    };
    sqlx::query("UPDATE root_context_requests SET reason=? WHERE contribution_id=? AND scope=?")
        .bind(reason)
        .bind(contribution.as_str())
        .bind(scope_text)
        .execute(db)
        .await?;
    Ok(())
}
pub async fn prepare_binding(
    db: &SqlitePool,
    binding: &RootBinding,
) -> Result<RootContextPreparation, AdminError> {
    let mut conn = admin::begin_write(db).await?;
    let result = async {
        let state=inventory_state_conn(&mut conn).await?;
        if !state.is_bound() || !binding_current(&mut conn,binding,true).await? { return Err(AdminError::Conflict); }
        let mut canonical=binding.clone();
        canonical.cases.sort_by(|a,b|a.case_id.cmp(&b.case_id));
        for case in &mut canonical.cases { case.samples.sort_by(|a,b|a.image_id.cmp(&b.image_id)); }
        canonical.dependencies.sort_by(|a,b|a.dependency.cmp(&b.dependency).then(a.generation.cmp(&b.generation)));
        let payload=serde_json::to_string(&canonical).map_err(|_|AdminError::Corrupt)?;
        let key=digest(state.revision,&payload);
        let scope=admin::scope_json(&binding.scope)?;
        sqlx::query("INSERT INTO root_context_bindings(digest,contribution_id,scope,inventory_revision,payload) VALUES (?,?,?,?,?) ON CONFLICT DO NOTHING").bind(&key).bind(binding.contribution_id.as_str()).bind(scope).bind(state.revision).bind(payload).execute(&mut *conn).await?;
        preparation_conn(&mut conn,&binding.contribution_id,&binding.scope).await
    }.await;
    admin::finish(&mut conn, result).await
}
pub async fn pending_proposals(db: &SqlitePool) -> Result<Vec<RootContextPreparation>, AdminError> {
    let mut tx = db.begin().await?;
    let rows: Vec<(String,String)>=sqlx::query_as("SELECT contribution_id,scope FROM root_context_proposals ORDER BY proposed_at,contribution_id,scope").fetch_all(&mut *tx).await?;
    let mut result = Vec::with_capacity(rows.len());
    for (id, scope) in rows {
        result.push(
            preparation_conn(
                &mut tx,
                &ContributionId::try_from(id).map_err(|_| AdminError::Corrupt)?,
                &admin::parse_scope(Some(&scope))?.ok_or(AdminError::Corrupt)?,
            )
            .await?,
        );
    }
    tx.commit().await?;
    Ok(result)
}
pub(crate) async fn propose(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    scope: &Scope,
    actor: &CredentialId,
    reason: &str,
) -> Result<RootContextPreparation, AdminError> {
    let inserted=sqlx::query("INSERT INTO root_context_proposals(contribution_id,scope,actor,reason,proposed_at) VALUES (?,?,?,?,?) ON CONFLICT(contribution_id,scope) DO NOTHING").bind(contribution.as_str()).bind(admin::scope_json(scope)?).bind(actor.as_str()).bind(reason).bind(now_unix()).execute(&mut *conn).await?.rows_affected();
    if inserted != 0 {
        audit::insert(
            conn,
            AuditKind::RootContextProposed,
            &json!({"actor":actor,"contribution_id":contribution,"scope":scope,"reason":reason}),
        )
        .await?;
    }
    let result = preparation_conn(conn, contribution, scope).await?;
    if result.status == "awaiting_context" {
        enqueue_preparation(conn, contribution, scope).await?;
    }
    Ok(result)
}
pub(crate) async fn validate_admission(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    scope: &Scope,
    key: &str,
) -> Result<(), AdminError> {
    let state = inventory_state_conn(conn).await?;
    let payload: Option<String>=sqlx::query_scalar("SELECT payload FROM root_context_bindings b WHERE digest=? AND contribution_id=? AND scope=? AND inventory_revision=? AND NOT EXISTS (SELECT 1 FROM root_context_admission_links l WHERE l.digest=b.digest) AND NOT EXISTS(SELECT 1 FROM root_admissions a JOIN root_context_admission_links l ON l.root_id=a.id WHERE a.contribution_id=b.contribution_id AND l.family=json_extract(b.payload,'$.realization.target.family') AND a.revoked_at IS NULL)").bind(key).bind(contribution.as_str()).bind(admin::scope_json(scope)?).bind(state.revision).fetch_optional(&mut *conn).await?;
    let Some(payload) = payload else {
        return Err(AdminError::Conflict);
    };
    if digest(state.revision, &payload) != key
        || !binding_current(conn, &parse_binding(&payload)?, true).await?
    {
        return Err(AdminError::Conflict);
    }
    Ok(())
}
pub(crate) async fn link_admission(
    conn: &mut SqliteConnection,
    root: &RootAdmissionId,
    contribution: &ContributionId,
    scope: &Scope,
    key: &str,
) -> Result<(), AdminError> {
    sqlx::query("INSERT INTO root_context_admission_links(root_id,digest,family) SELECT ?,digest,json_extract(payload,'$.realization.target.family') FROM root_context_bindings WHERE digest=?").bind(root.as_str()).bind(key).execute(&mut *conn).await?;
    sqlx::query("DELETE FROM root_context_proposals WHERE contribution_id=? AND scope=?")
        .bind(contribution.as_str())
        .bind(admin::scope_json(scope)?)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct ActiveRootRow {
    id: String,
    contribution_id: String,
    scope: String,
    admitted_at: i64,
    body_id: String,
    payload: Option<String>,
    digest: Option<String>,
    inventory_revision: Option<i64>,
    family: Option<String>,
}

async fn active_root_rows(
    conn: &mut SqliteConnection,
    look: Option<&LookSlug>,
) -> Result<Vec<ActiveRootRow>, AdminError> {
    let look = look.map(LookSlug::as_str);
    Ok(sqlx::query_as(
        "SELECT a.id,a.contribution_id,a.scope,a.admitted_at,c.body_id,b.payload,b.digest,b.inventory_revision,l.family
         FROM root_admissions a JOIN contributions c ON c.id=a.contribution_id
         LEFT JOIN root_context_admission_links l ON l.root_id=a.id
         LEFT JOIN root_context_bindings b ON b.digest=l.digest
         WHERE a.revoked_at IS NULL AND (? IS NULL OR l.family IS NULL OR l.family=?)
         ORDER BY a.admitted_at,a.id",
    )
    .bind(look)
    .bind(look)
    .fetch_all(&mut *conn)
    .await?)
}

impl ActiveRootRow {
    fn admission(&self) -> Result<ActiveRootAdmission, AdminError> {
        Ok(ActiveRootAdmission {
            id: RootAdmissionId::try_from(self.id.clone()).map_err(|_| AdminError::Corrupt)?,
            contribution: ContributionId::try_from(self.contribution_id.clone())
                .map_err(|_| AdminError::Corrupt)?,
            scope: admin::parse_scope(Some(&self.scope))?.ok_or(AdminError::Corrupt)?,
            admitted_at: self.admitted_at,
        })
    }

    async fn resolve_binding(
        &self,
        conn: &mut SqliteConnection,
        admission: &ActiveRootAdmission,
    ) -> Result<(Option<RootBinding>, Option<String>), AdminError> {
        let (Some(payload), Some(key), Some(revision)) =
            (&self.payload, &self.digest, self.inventory_revision)
        else {
            return Ok((None, Some("missing_context".to_owned())));
        };
        if digest(revision, payload) == *key
            && let Ok(binding) = parse_binding(payload)
            && binding.contribution_id == admission.contribution
            && binding.scope == admission.scope
            && self.family.as_deref() == Some(binding.realization.target.family.as_str())
            && binding_current(conn, &binding, false).await?
        {
            return Ok((Some(binding), None));
        }
        Ok((None, Some("invalidated_context".to_owned())))
    }
}

async fn load_family_conn(
    conn: &mut SqliteConnection,
    look: &LookSlug,
) -> Result<FamilyInventory, AdminError> {
    let state = inventory_state_conn(conn).await?;
    let rows = active_root_rows(conn, Some(look)).await?;
    let mut roots = Vec::new();
    let mut commitments = Vec::new();
    for row in rows {
        let admission = row.admission()?;
        if !admission.scope.covers(
            look,
            &BodyId::new(&row.body_id).map_err(|_| AdminError::Corrupt)?,
        ) {
            continue;
        }
        let (binding, missing) = row.resolve_binding(conn, &admission).await?;
        commitments.push(json!([
            admission.id,
            admission.contribution,
            admission.scope,
            row.digest,
            missing
        ]));
        roots.push(InventoryRoot {
            admission,
            binding,
            missing,
        });
    }
    let commitment = json!([state, look, commitments]).to_string();
    Ok(FamilyInventory {
        digest: digest(state.revision, &commitment),
        state,
        look: look.clone(),
        roots,
    })
}
pub async fn load_family_inventory(
    db: &SqlitePool,
    look: &LookSlug,
) -> Result<FamilyInventory, AdminError> {
    let mut tx = db.begin().await?;
    let result = load_family_conn(&mut tx, look).await?;
    tx.commit().await?;
    Ok(result)
}
pub async fn weight_eligible_admissions(
    conn: &mut SqliteConnection,
) -> Result<BTreeSet<RootAdmissionId>, AdminError> {
    let state = inventory_state_conn(conn).await?;
    let rows = active_root_rows(conn, None).await?;
    let mut ids = BTreeSet::new();
    for row in rows {
        let admission = row.admission()?;
        if !state.is_bound() || row.resolve_binding(conn, &admission).await?.0.is_some() {
            ids.insert(admission.id);
        }
    }
    Ok(ids)
}
pub async fn assert_current(
    conn: &mut SqliteConnection,
    inventory: &FamilyInventory,
) -> Result<bool, AdminError> {
    let current = load_family_conn(conn, &inventory.look).await?;
    Ok(current.state == inventory.state && current.digest == inventory.digest)
}
pub async fn family_gate_current(
    conn: &mut SqliteConnection,
    inventory: &FamilyInventory,
) -> Result<bool, AdminError> {
    if !inventory.state.is_bound() {
        return Ok(true);
    }
    let stored: Option<String> =
        sqlx::query_scalar("SELECT commitment FROM root_family_gate_cache WHERE family=?")
            .bind(inventory.look.as_str())
            .fetch_optional(&mut *conn)
            .await?;
    Ok(stored.as_deref() == Some(inventory.digest.as_str())
        && assert_current(conn, inventory).await?)
}
pub async fn mark_family_gate_evaluated(
    conn: &mut SqliteConnection,
    inventory: &FamilyInventory,
) -> Result<(), AdminError> {
    if !inventory.state.is_bound() {
        return Ok(());
    }
    if !assert_current(conn, inventory).await? {
        return Err(AdminError::Conflict);
    }
    sqlx::query("INSERT INTO root_family_gate_cache(family,commitment) VALUES (?,?) ON CONFLICT(family) DO UPDATE SET commitment=excluded.commitment").bind(inventory.look.as_str()).bind(&inventory.digest).execute(&mut *conn).await?;
    Ok(())
}
pub async fn record_decision(
    conn: &mut SqliteConnection,
    inventory: &FamilyInventory,
    decision_key: &str,
    comparisons: &[(ContributionId, Value)],
) -> Result<(), AdminError> {
    if !assert_current(conn, inventory).await? {
        return Err(AdminError::Conflict);
    }
    for (id, comparison) in comparisons {
        if !inventory
            .roots
            .iter()
            .any(|r| r.admission.contribution == *id)
        {
            return Err(AdminError::Conflict);
        }
        sqlx::query("INSERT INTO root_context_decisions(decision_key,contribution_id,payload) VALUES (?,?,?)").bind(decision_key).bind(id.as_str()).bind(comparison.to_string()).execute(&mut *conn).await?;
    }
    Ok(())
}
pub async fn withdraw(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    now: i64,
) -> Result<(), sqlx::Error> {
    if !inventory_state_conn(conn)
        .await
        .map_err(|e| sqlx::Error::Protocol(e.to_string()))?
        .is_bound()
    {
        return Ok(());
    }
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id,scope FROM root_admissions WHERE contribution_id=? AND revoked_at IS NULL",
    )
    .bind(contribution.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut affected = !rows.is_empty();
    for (id, scope) in rows {
        let root =
            RootAdmissionId::try_from(id).map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        let scope = admin::parse_scope(Some(&scope))
            .map_err(|e| sqlx::Error::Protocol(e.to_string()))?
            .ok_or_else(|| sqlx::Error::Protocol("missing root scope".into()))?;
        let revoked =
            admin::revoke_root_evidence_conn(conn, &root, &scope, contribution.as_str(), now)
                .await
                .map_err(|e| sqlx::Error::Protocol(e.to_string()))?;
        audit::insert(conn,AuditKind::RootRevoked,&json!({"event":"root_revoked","actor":"contribution_withdrawal","root_admission":root,"contribution_id":contribution,"scope":scope,"reason":"withdrawal","lut_dependents":revoked.lut_dependents})).await?;
    }
    affected|=sqlx::query("DELETE FROM root_context_decisions WHERE decision_key IN (SELECT decision_key FROM root_context_decisions WHERE contribution_id=?)").bind(contribution.as_str()).execute(&mut *conn).await?.rows_affected()!=0;
    for table in [
        "root_context_bindings",
        "root_context_requests",
        "root_context_proposals",
    ] {
        let deleted = sqlx::query(&format!("DELETE FROM {table} WHERE contribution_id=?"))
            .bind(contribution.as_str())
            .execute(&mut *conn)
            .await?
            .rows_affected()
            != 0;
        affected |= table == "root_context_bindings" && deleted;
    }
    if affected {
        sqlx::query("DELETE FROM root_family_gate_cache")
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}
