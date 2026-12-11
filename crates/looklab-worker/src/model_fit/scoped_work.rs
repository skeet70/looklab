// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_fit::hierarchical::{
    CalibrationPin, FamilyNativeEndpoint, NativeAttempt, fit_calibration_release,
    fit_experimental_body_calibration, fit_family_recipe,
};
use looklab_schema::{CalibrationLane, CalibrationVersionId, JointNoProposal, NumericalFailure};
use looklab_server::model_store::{
    CalibrationBodyPins, CalibrationInputDigest, CalibrationMember, CalibrationPayloadHash,
    CalibrationPinHealth, CalibrationProvenance, NewCalibrationVersion, StationarityUpperNats,
};

use super::*;
use crate::jobs::{CalibrationJob, RealizationJob, RealizationPhase};

const FIT_RETRY_DELAY_SECONDS: i64 = 60;

enum NumericalScope<'a> {
    Calibration(Sha256Hex),
    Family(&'a LookId),
}

struct BlockerDetails<'a> {
    failure: Option<&'a NumericalFailure>,
    dependencies: &'a [DependencyRef],
    previous_calibration: Option<CalibrationVersionId>,
}

impl NumericalScope<'_> {
    fn kind(&self) -> model_store::NumericalBlocker {
        match self {
            Self::Calibration(_) => model_store::NumericalBlocker::Calibration,
            Self::Family(_) => model_store::NumericalBlocker::Family,
        }
    }

    fn key(&self) -> std::borrow::Cow<'_, str> {
        match self {
            Self::Calibration(key) => key.to_hex().into(),
            Self::Family(key) => key.as_str().into(),
        }
    }

    fn log_advanced_no_proposal(&self, diagnostic: JointNoProposal) {
        tracing::debug!(
            scope_kind = self.kind().as_str(),
            scope = %self.key(),
            core_component = diagnostic.component,
            sweep = diagnostic.sweep,
            trial_evaluations = 0,
            reason = ?diagnostic.reason,
            "checkpoint advanced after joint sweep stalled without a proposal"
        );
    }

    async fn clear(&self, conn: &mut sqlx::SqliteConnection) -> Result<()> {
        sqlx::query("DELETE FROM model_numerical_blockers WHERE kind = ? AND scope = ?")
            .bind(self.kind().as_str())
            .bind(self.key().as_ref())
            .execute(conn)
            .await?;
        Ok(())
    }

    async fn blocked(&self, conn: &mut sqlx::SqliteConnection, digest: Sha256Hex) -> Result<bool> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM model_numerical_blockers
             WHERE kind = ? AND scope = ? AND input_digest = ?)",
        )
        .bind(self.kind().as_str())
        .bind(self.key().as_ref())
        .bind(digest.to_hex())
        .fetch_one(conn)
        .await?)
    }

    async fn record(
        &self,
        conn: &mut sqlx::SqliteConnection,
        digest: Sha256Hex,
        subjects: impl IntoIterator<Item = SubjectKey>,
        details: BlockerDetails<'_>,
        now: i64,
    ) -> Result<()> {
        let key = self.key();
        let failure = details.failure.map(serde_json::to_string).transpose()?;
        let contribution_ids: BTreeSet<_> = details
            .dependencies
            .iter()
            .filter(|dependency| dependency.kind == DependencyKind::Contribution)
            .map(|dependency| dependency.target.as_str())
            .collect();
        let (owner, previous) = match self {
            Self::Calibration(_) => (
                "calibration_version",
                details.previous_calibration.map(|version| version.to_hex()),
            ),
            Self::Family(family) => {
                let previous: Option<String> = sqlx::query_scalar(
                    "SELECT look || '@' || version FROM look_versions
                     WHERE look = ? AND status = 'published' ORDER BY version DESC LIMIT 1",
                )
                .bind(family.as_str())
                .fetch_optional(&mut *conn)
                .await?;
                ("family_head", previous)
            }
        };
        let added_evidence: String = sqlx::query_scalar(
            "SELECT json_group_array(json_object('id', id, 'body', body_id, 'uploaded_at', created_at))
             FROM (SELECT id, body_id, created_at FROM contributions
                   WHERE id IN (SELECT value FROM json_each(?))
                     AND NOT EXISTS (
                         SELECT 1 FROM model_dependencies
                         WHERE owner_kind = ? AND owner_id = ? AND kind = 'contribution' AND target = contributions.id
                     )
                   ORDER BY created_at, id)",
        )
        .bind(serde_json::to_string(&contribution_ids)?)
        .bind(owner)
        .bind(previous)
        .fetch_one(&mut *conn)
        .await?;
        for subject in subjects {
            sqlx::query("INSERT INTO model_numerical_blockers (kind, scope, subject_key, input_digest, blocked_at, failure, added_evidence)
                         VALUES (?, ?, ?, ?, ?, ?, ?)")
                .bind(self.kind().as_str()).bind(key.as_ref()).bind(subject.as_str())
                .bind(digest.to_hex()).bind(now).bind(&failure).bind(&added_evidence)
                .execute(&mut *conn).await?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct StoredCalibration {
    pub(super) pin: CalibrationPin,
    pub(super) modes: BTreeMap<UploadBodyId, BodyModes>,
    pub(super) sigma: ContributorNoise,
    pub(super) aliases: BTreeMap<looklab_trust::CredentialId, EffectiveContributorId>,
    #[serde(default)]
    pub(super) captures: Vec<looklab_fit::CaptureNuisance>,
    #[serde(default)]
    pub(super) origin_sets: Vec<looklab_fit::CaptureOriginSet>,
    #[serde(default)]
    pub(super) capture_gauges: Vec<looklab_fit::CaptureGauge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    firmware_references: Vec<(BodyRealizationId, FirmwareId)>,
    chart_illuminants: Vec<(ImageRef, ChartIlluminant)>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ChartIlluminant {
    EstimatedAsShotWhiteBalance(Cct),
}
#[derive(Clone)]
struct CalibrationScope<'a> {
    lane: CalibrationLane,
    members: BTreeMap<LookId, (&'a FamilyPlan, Vec<&'a ScopeMember>)>,
}

impl CalibrationScope<'_> {
    fn members(&self) -> BTreeSet<CalibrationMember> {
        self.members
            .iter()
            .flat_map(|(family, (_, members))| {
                members.iter().map(move |member| CalibrationMember {
                    family: family.clone(),
                    realization: member.realization.clone(),
                })
            })
            .collect()
    }

    fn bodies(&self) -> BTreeSet<UploadBodyId> {
        self.members
            .values()
            .flat_map(|(_, members)| members.iter().map(|member| member.body.clone()))
            .collect()
    }

    fn key(&self) -> Result<Sha256Hex> {
        digest(&(self.lane, self.members()))
    }
}

fn digest(value: &impl Serialize) -> Result<Sha256Hex> {
    Ok(Sha256Hex::from_bytes(
        Sha256::digest(serde_json::to_vec(value)?).into(),
    ))
}

struct CalibrationFingerprint<'a> {
    scope: Sha256Hex,
    native: looklab_fit::hierarchical::NativeStageDigest,
    modes: &'a BTreeMap<UploadBodyId, BodyModes>,
    contributors: &'a BTreeMap<looklab_trust::CredentialId, EffectiveContributorId>,
    governed: Vec<&'a DependencyGeneration>,
    schemas: BTreeMap<&'a UploadBodyId, Sha256Hex>,
    body_evidence: &'a BTreeMap<UploadBodyId, model_store::CalibrationBodyEvidence>,
}

impl CalibrationFingerprint<'_> {
    fn digest(&self, designation: Option<&admin::GaugeDesignation>) -> Result<Sha256Hex> {
        digest(&(
            self.scope,
            self.native.0,
            self.modes,
            self.contributors,
            &self.governed,
            &self.schemas,
            designation.map(|designation| &designation.reference),
            self.body_evidence,
        ))
    }
}

async fn scopes<'a>(
    conn: &mut sqlx::SqliteConnection,
    plans: &'a [FamilyPlan],
) -> Result<Vec<CalibrationScope<'a>>> {
    let mut experimental = BTreeMap::<_, CalibrationScope<'_>>::new();
    for plan in plans.iter().filter(|plan| !plan.nonmembers.is_empty()) {
        let Some(head) = &plan.head else { continue };
        let calibration = model_store::family_calibration_pin(conn, &head.target).await?;
        for member in &plan.nonmembers {
            if let Some(id) = calibration
                && model_store::calibration_body_state(conn, id, &member.body)
                    .await?
                    .is_some()
            {
                continue;
            }
            experimental
                .entry(member.body.clone())
                .or_insert_with(|| CalibrationScope {
                    lane: CalibrationLane::Experimental,
                    members: BTreeMap::new(),
                })
                .members
                .entry(plan.family_id.clone())
                .or_insert_with(|| (plan, Vec::new()))
                .1
                .push(member);
        }
    }
    let mut seeded = BTreeSet::new();
    for plan in plans.iter().filter(|plan| plan.kind != PlanKind::Qualified) {
        let Some(first) = plan.members.first() else {
            continue;
        };
        if !plan.members.iter().all(|member| member.body == first.body) {
            continue;
        }
        if let Some(scope) = experimental.get_mut(&first.body) {
            scope
                .members
                .entry(plan.family_id.clone())
                .or_insert_with(|| {
                    seeded.insert(plan.family_id.clone());
                    (plan, plan.members.iter().collect())
                });
        }
    }
    let mut output: Vec<_> = group_components(plans)
        .into_iter()
        .filter_map(|plans| {
            let lane = lane(plans.first()?);
            let members: BTreeMap<_, _> = plans
                .into_iter()
                .filter(|plan| !plan.members.is_empty() && !seeded.contains(&plan.family_id))
                .map(|plan| {
                    (
                        plan.family_id.clone(),
                        (plan, plan.members.iter().collect()),
                    )
                })
                .collect();
            (!members.is_empty()).then_some(CalibrationScope { lane, members })
        })
        .collect();
    output.extend(experimental.into_values());
    Ok(output)
}

fn lane(plan: &FamilyPlan) -> CalibrationLane {
    match plan.kind {
        PlanKind::Qualified => CalibrationLane::Qualified,
        PlanKind::Seed | PlanKind::SeedAdvance => CalibrationLane::Seed,
    }
}

pub(super) async fn load(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    id: CalibrationVersionId,
) -> Result<Option<(model_store::CalibrationVersion, StoredCalibration)>> {
    let Some(release) = model_store::calibration_version(conn, id).await? else {
        return Ok(None);
    };
    let payload: StoredCalibration =
        serde_json::from_slice(&read_blob(config, &release.payload.0)?)?;
    if release
        .capture_ids
        .iter()
        .copied()
        .ne(payload.captures.iter().map(|capture| capture.id))
    {
        return Err(WorkerError::Data(
            "calibration capture dependencies differ from the payload".to_owned(),
        ));
    }
    Ok(Some((release, payload)))
}

async fn prior_capture_gauges(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    expected: &BTreeSet<CalibrationVersionId>,
    modes: &BTreeMap<UploadBodyId, BodyModes>,
) -> Result<Vec<looklab_fit::CaptureGauge>> {
    use looklab_fit::CaptureGauge;
    let mut gauges = Vec::new();
    if expected.is_empty() {
        return Ok(gauges);
    }
    let mut conn = db_pool.acquire().await?;
    for id in expected {
        let (_, stored) = load(&mut conn, config, *id)
            .await?
            .ok_or_else(|| WorkerError::Data("previous calibration is missing".to_owned()))?;
        for gauge in stored.capture_gauges {
            let gauge = match gauge {
                CaptureGauge::Exposure { body, mode } => {
                    let Some(current) = modes.get(&body) else {
                        continue;
                    };
                    let key = stored
                        .modes
                        .get(&body)
                        .and_then(|inventory| inventory.exposure.get(&mode))
                        .ok_or_else(|| {
                            WorkerError::Data(
                                "saved capture exposure gauge has no inventory key".to_owned(),
                            )
                        })?;
                    let Some(mode) = current
                        .exposure
                        .iter()
                        .find_map(|(mode, value)| (key == value).then_some(*mode))
                    else {
                        continue;
                    };
                    CaptureGauge::Exposure { body, mode }
                }
                CaptureGauge::Wb { body, mode } => {
                    let Some(current) = modes.get(&body) else {
                        continue;
                    };
                    let key = stored
                        .modes
                        .get(&body)
                        .and_then(|inventory| inventory.wb.get(&mode))
                        .ok_or_else(|| {
                            WorkerError::Data(
                                "saved capture WB gauge has no inventory key".to_owned(),
                            )
                        })?;
                    let Some(mode) = current
                        .wb
                        .iter()
                        .find_map(|(mode, value)| (key == value).then_some(*mode))
                    else {
                        continue;
                    };
                    CaptureGauge::Wb { body, mode }
                }
            };
            if !gauges.contains(&gauge) {
                gauges.push(gauge);
            }
        }
    }
    Ok(gauges)
}

pub(super) fn bind_capture_pins(
    options: &mut HierOptions,
    input: &HierInput,
    captures: &[looklab_fit::CaptureNuisance],
    origin_sets: &[looklab_fit::CaptureOriginSet],
    capture_gauges: &[looklab_fit::CaptureGauge],
) -> bool {
    let mut present = BTreeMap::new();
    for tag in input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .flat_map(|realization| &realization.images)
    {
        if let Some(id) = tag.image.capture_id {
            let native = tag.image.intent == ImageIntent::Native;
            present
                .entry(id)
                .and_modify(|has_native| *has_native |= native)
                .or_insert(native);
        }
    }
    options.pinned_captures = captures
        .iter()
        .filter(|capture| present.contains_key(&capture.id))
        .copied()
        .collect();
    options.capture_gauges = capture_gauges.to_vec();
    let uses_calibration_origin = options
        .pinned_captures
        .iter()
        .any(|capture| present[&capture.id]);
    options.pinned_origin_sd = if uses_calibration_origin {
        input.families.first().and_then(|family| {
            origin_sets
                .iter()
                .find(|set| {
                    set.families
                        .iter()
                        .any(|target| target.family == family.target.family)
                })
                .and_then(|set| set.sd)
        })
    } else {
        None
    };
    uses_calibration_origin
}

#[cfg(test)]
#[test]
fn family_inputs_pin_only_captures_present_in_their_training_rows() {
    use looklab_fit::{CaptureId, CaptureNuisance};
    let mut input = looklab_fit::synth::multi_body(&looklab_fit::synth::MultiBodyConfig {
        bodies: 1,
        images_per_body: 2,
        look_families: 1,
        samples_per_image: 8,
        ..Default::default()
    })
    .body_data();
    let old = CaptureId::Image([1; 16]);
    let new = CaptureId::Image([2; 16]);
    let removed = CaptureId::Image([3; 16]);
    let images = &mut input.bodies[0].realizations[0].images;
    images[0].image.capture_id = Some(old);
    images[1].image.capture_id = Some(new);
    let nuisance = |id| CaptureNuisance {
        id,
        exposure: 0.25,
        wb_log_r: -0.1,
        wb_log_b: 0.1,
        covariance: [[0.1, 0.0, 0.0], [0.0, 0.1, 0.0], [0.0, 0.0, 0.1]],
    };
    let pin = nuisance(old);
    let mut options = HierOptions::default();
    let origin = looklab_model::file::ExposureOriginSd::checked(0.04).unwrap();
    let set = looklab_fit::CaptureOriginSet {
        families: vec![input.families[0].target.clone()],
        sd: Some(origin),
    };
    assert!(bind_capture_pins(
        &mut options,
        &input,
        &[pin, nuisance(removed)],
        std::slice::from_ref(&set),
        &[],
    ));
    assert_eq!(options.pinned_captures, vec![pin]);
    assert_eq!(options.pinned_origin_sd, Some(origin));
    let mut recipe = input.bodies[0].realizations[0].images.remove(0);
    assert!(!bind_capture_pins(
        &mut options,
        &input,
        &[pin],
        std::slice::from_ref(&set),
        &[],
    ));
    assert!(options.pinned_captures.is_empty());
    assert_eq!(options.pinned_origin_sd, None);
    recipe.image.intent = ImageIntent::Recipe;
    input.bodies[0].realizations[0].images.push(recipe);
    assert!(!bind_capture_pins(
        &mut options,
        &input,
        &[pin],
        &[set],
        &[]
    ));
    assert_eq!(options.pinned_captures, vec![pin]);
    assert_eq!(options.pinned_origin_sd, None);
}

pub(super) async fn family_pin(
    conn: &mut sqlx::SqliteConnection,
    plan: &FamilyPlan,
) -> Result<Option<CalibrationVersionId>> {
    let Some(first) = plan.members.first() else {
        return Ok(None);
    };
    let lane = lane(plan);
    let lanes = [
        Some(lane),
        (lane == CalibrationLane::Seed).then_some(CalibrationLane::Experimental),
    ];
    for lane in lanes.into_iter().flatten() {
        let Some(id) = model_store::current_calibration(conn, &first.body, lane).await? else {
            continue;
        };
        let members = model_store::calibration_members(conn, id).await?;
        let mut covered = true;
        for member in &plan.members {
            if !members.contains(&CalibrationMember {
                family: plan.family_id.clone(),
                realization: member.realization.clone(),
            }) || model_store::current_calibration_binding(conn, &member.body, lane).await?
                != Some(id)
            {
                covered = false;
                break;
            }
        }
        if covered {
            if lane != CalibrationLane::Experimental {
                let pinned: Option<i64> = sqlx::query_scalar(
                    "SELECT gauge_designation FROM model_calibration_versions WHERE id = ?",
                )
                .bind(id.to_hex())
                .fetch_one(&mut *conn)
                .await?;
                let designations = admin::gauge_designations(conn).await?;
                let current = designations.iter().rev().find(|designation| {
                    members
                        .iter()
                        .any(|member| member.realization.body == designation.reference.body)
                });
                let pinned = designations
                    .iter()
                    .find(|designation| Some(designation.id.get()) == pinned);
                if current.map(|designation| &designation.reference)
                    != pinned.map(|designation| &designation.reference)
                {
                    return Ok(None);
                }
            }
            return Ok(Some(id));
        }
    }
    Ok(None)
}

pub(super) async fn queue_firmware_family_update(
    conn: &mut sqlx::SqliteConnection,
    plan: &FamilyPlan,
    now: i64,
) -> Result<()> {
    let subject = model_store::register_subject(
        conn,
        &ModelSubject::SharedFamily {
            family: plan.family_id.clone(),
        },
        now,
    )
    .await?;
    let calibration = family_pin(conn, plan).await?;
    if let Some(calibration) = calibration {
        let queued: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM jobs WHERE kind = 'family_update' AND status = 'queued'
             AND json_extract(payload, '$.family') = ? AND json_extract(payload, '$.calibration') = ?)",
        )
        .bind(plan.family_id.as_str())
        .bind(calibration.to_hex())
        .fetch_one(&mut *conn)
        .await?;
        if queued {
            return Ok(());
        }
    }
    let generation = model_store::note_evidence_arrival(conn, &subject, now).await?;
    if let Some(calibration) = calibration {
        enqueue_once(
            conn,
            &JobPayload::FamilyUpdate(FamilyJob {
                family: plan.family_id.clone(),
                calibration,
                generation,
                force: false,
            }),
            now,
        )
        .await?;
        mark_dispatched(conn, &subject, generation).await?;
    }
    Ok(())
}

pub(super) async fn bind_firmware_reference_and_queue(
    conn: &mut sqlx::SqliteConnection,
    plan: &FamilyPlan,
    realization: &BodyRealizationId,
    captures: &BTreeMap<looklab_schema::FirmwareVersion, usize>,
    now: i64,
) -> Result<Option<looklab_schema::FirmwareVersion>> {
    let reference = model_store::bind_firmware_reference(conn, realization, captures, now).await?;
    if matches!(
        reference,
        model_store::FirmwareReferenceBinding::Reanchored(_)
    ) {
        queue_firmware_family_update(conn, plan, now).await?;
    }
    Ok(reference.into_version())
}

pub(super) async fn enqueue_once(
    conn: &mut sqlx::SqliteConnection,
    payload: &JobPayload,
    now: i64,
) -> Result<()> {
    enqueue_with_priority(conn, payload, now, false).await
}

async fn enqueue_with_priority(
    conn: &mut sqlx::SqliteConnection,
    payload: &JobPayload,
    now: i64,
    continuation: bool,
) -> Result<()> {
    let (kind, payload) = payload.encode()?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM jobs WHERE kind = ? AND payload = ?)")
            .bind(kind.as_str())
            .bind(&payload)
            .fetch_one(&mut *conn)
            .await?;
    if !exists {
        crate::jobs::insert_with_priority(conn, &kind, &payload, now, continuation).await?;
    }
    Ok(())
}

async fn generations(
    conn: &mut sqlx::SqliteConnection,
    lane: CalibrationLane,
    bodies: &BTreeSet<UploadBodyId>,
) -> Result<Vec<(UploadBodyId, i64, i64)>> {
    let mut result = Vec::with_capacity(bodies.len());
    for body in bodies {
        let (generation, dispatched) = sqlx::query_as(
            "SELECT generation, dispatched_generation FROM model_calibration_pending WHERE body = ? AND lane = ?",
        ).bind(body.as_str()).bind(lane.as_str()).fetch_optional(&mut *conn).await?.unwrap_or_default();
        result.push((body.clone(), generation, dispatched));
    }
    Ok(result)
}

async fn current(
    conn: &mut sqlx::SqliteConnection,
    scope: &CalibrationScope<'_>,
    bodies: &BTreeSet<UploadBodyId>,
) -> Result<BTreeSet<CalibrationVersionId>> {
    let mut current = BTreeSet::new();
    for body in bodies {
        current.extend(model_store::current_calibration_binding(conn, body, scope.lane).await?);
    }
    if scope.lane != CalibrationLane::Experimental {
        for family in scope.members.keys() {
            current
                .extend(model_store::current_family_calibrations(conn, family, scope.lane).await?);
        }
    }
    Ok(current)
}

pub(super) async fn dispatch(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    requested: &[UploadBodyId],
    force: Option<&BTreeSet<LookSlug>>,
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    let mut observed = observe_pending(db_pool).await?;
    let plans = discover(db_pool, config, &[]).await?;
    let included_plans: BTreeSet<_> = plans
        .iter()
        .filter(|plan| {
            requested.is_empty()
                || plan
                    .members
                    .iter()
                    .chain(&plan.nonmembers)
                    .any(|member| requested.contains(&member.body))
        })
        .map(|plan| &plan.family)
        .collect();
    if !requested.is_empty() {
        observed.retain(|row| match &row.body {
            Some(body) => requested.contains(body),
            None => row
                .family
                .as_ref()
                .is_some_and(|family| included_plans.contains(family)),
        });
    }
    let now = now_unix();
    let mut tx = model_store::begin_immediate(db_pool).await?;
    check_body_resources(&mut tx, config, &plans, now).await?;
    let scopes = scopes(&mut tx, &plans).await?;
    sqlx::query("UPDATE model_calibration_schedule SET active = 0 WHERE active = 1")
        .execute(&mut *tx)
        .await?;
    for scope in scopes {
        let bodies = scope.bodies();
        let Some(body) = bodies.first() else { continue };
        let key = scope.key()?;
        let schedule: Option<(i64, bool, bool)> = sqlx::query_as(
            "SELECT next_due, checkpoint IS NOT NULL,
                    COALESCE(waiting_reason = 'uncertified' AND checkpoint IS NULL, 0)
             FROM model_calibration_schedule WHERE scope = ?",
        )
        .bind(key.to_hex())
        .fetch_optional(&mut *tx)
        .await?;
        let next = schedule.map(|(next, _, _)| next);
        let stalled = schedule.is_some_and(|(_, _, stalled)| stalled);
        if next.is_some() {
            sqlx::query("UPDATE model_calibration_schedule SET active = 1 WHERE scope = ?")
                .bind(key.to_hex())
                .execute(&mut *tx)
                .await?;
        }
        if !requested.is_empty() && !requested.iter().any(|body| bodies.contains(body)) {
            continue;
        }
        let pending = generations(&mut tx, scope.lane, &bodies).await?;
        let active = current(&mut tx, &scope, &bodies).await?;
        let mut ready = false;
        for id in &active {
            if model_store::calibration_members(&mut tx, *id).await? == scope.members()
                && model_store::calibration_pin_health(&mut tx, *id).await?
                    != CalibrationPinHealth::Unusable
            {
                ready = true;
                break;
            }
        }
        let bootstrap = observed
            .iter()
            .filter(|row| {
                row.generation > row.dispatched
                    && scope.members.iter().any(|(family, (_, members))| {
                        row.subject == SubjectKey::for_family(family)
                            || members
                                .iter()
                                .any(|member| row.subject == member_key(member))
                    })
            })
            .map(|row| (&row.subject, row.generation))
            .collect::<Vec<_>>();
        if next.is_none_or(|next| !stalled && next <= now)
            || pending.iter().any(|(_, g, c)| g > c)
            || (!ready || stalled) && !bootstrap.is_empty()
        {
            let request = digest(&(
                next,
                pending
                    .iter()
                    .map(|(body, g, _)| (body, g))
                    .collect::<Vec<_>>(),
                active,
                &bootstrap,
            ))?;
            enqueue_with_priority(
                &mut tx,
                &JobPayload::CalibrationRelease(CalibrationJob {
                    body: body.clone(),
                    lane: scope.lane,
                    scope: key,
                    request,
                }),
                now,
                schedule.is_some_and(|(_, resumable, _)| resumable)
                    && !pending.iter().any(|(_, g, c)| g > c)
                    && bootstrap.is_empty(),
            )
            .await?;
            let due = now + config.calibration_interval.clamp(1, 604_800);
            sqlx::query(
                "INSERT INTO model_calibration_schedule (scope, next_due) VALUES (?, ?)
                         ON CONFLICT(scope) DO UPDATE SET next_due = excluded.next_due",
            )
            .bind(key.to_hex())
            .bind(due)
            .execute(&mut *tx)
            .await?;
            for (body, generation, _) in &pending {
                sqlx::query("UPDATE model_calibration_pending SET dispatched_generation = MAX(dispatched_generation, ?)
                             WHERE body = ? AND lane = ?")
                    .bind(generation).bind(body.as_str()).bind(scope.lane.as_str()).execute(&mut *tx).await?;
            }
        }
    }
    for plan in &plans {
        if !included_plans.contains(&plan.family) {
            continue;
        }
        let forced = force.is_some_and(|looks| looks.contains(&plan.family));
        let family = SubjectKey::for_family(&plan.family_id);
        if !plan.members.is_empty()
            && let Some(calibration) = family_pin(&mut tx, plan).await?
        {
            let generation = if forced {
                Some(model_store::note_evidence_arrival(&mut tx, &family, now).await?)
            } else {
                observed
                    .iter()
                    .find(|row| row.subject == family && row.generation > row.dispatched)
                    .map(|row| row.generation)
            };
            if let Some(generation) = generation {
                enqueue_once(
                    &mut tx,
                    &JobPayload::FamilyUpdate(FamilyJob {
                        family: plan.family_id.clone(),
                        calibration,
                        generation,
                        force: forced,
                    }),
                    now,
                )
                .await?;
                mark_dispatched(&mut tx, &family, generation).await?;
            }
        }
        for member in plan.members.iter().chain(&plan.nonmembers) {
            if !requested.is_empty() && !requested.contains(&member.body) {
                continue;
            }
            let subject = member_key(member);
            if let Some(row) = observed.iter().find(|row| row.subject == subject)
                && let Some(head) = &plan.head
            {
                enqueue_next_realization(&mut tx, &head.target, &subject, row.generation, now)
                    .await?;
            }
        }
    }
    for row in &observed {
        mark_dispatched(&mut tx, &row.subject, row.generation).await?;
    }
    tx.commit().await?;
    ack_unplanned_pending(db_pool, &observed, &plans, requested, None, now).await?;
    let mut blockers = Vec::new();
    for plan in plans.iter().filter(|plan| {
        plan.members.is_empty() && !plan.missing.is_empty() && included_plans.contains(&plan.family)
    }) {
        let bodies: BTreeSet<_> = plan
            .nonmembers
            .iter()
            .map(|member| &member.body)
            .filter(|body| requested.is_empty() || requested.contains(body))
            .collect();
        for body in bodies {
            blockers.extend(plan.missing.iter().map(|reason| {
                (
                    body.clone(),
                    plan.family.clone(),
                    RefitOutcome::Unavailable(reason.clone()),
                )
            }));
        }
    }
    Ok(blockers)
}

fn member_key(member: &ScopeMember) -> SubjectKey {
    ModelSubject::BodyRealization {
        realization: member.realization.clone(),
    }
    .key()
}

pub(super) async fn lease_current(
    conn: &mut sqlx::SqliteConnection,
    ownership: &JobOwnership,
    now: i64,
) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM jobs WHERE id = ? AND attempts = ? AND status = 'running' AND locked_until > ?)")
        .bind(ownership.id.as_str()).bind(ownership.attempts).bind(now).fetch_one(conn).await?)
}

pub(super) fn reserved_partition(
    pool: &LookPool,
    identity: &crate::pool::HoldoutIdentity,
) -> Result<Partition> {
    let mut assessment = BTreeSet::new();
    let mut training_groups = BTreeSet::new();
    let mut holdout = BTreeMap::new();
    for image in pool.images.iter().filter(|image| image.is_eligible()) {
        let group = evidence_group(image)?;
        let unit = identity.unit(image)?;
        if unit.is_reserved() {
            assessment.insert(group);
        } else {
            training_groups.insert(group);
            holdout.insert(image.image.id, unit);
        }
    }
    training_groups.retain(|group| !assessment.contains(group));
    if training_groups.is_empty() {
        assessment.clear();
    }
    Ok(Partition {
        assessment,
        training_groups,
        holdout,
    })
}

pub(crate) async fn calibrate(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    request: &CalibrationJob,
) -> Result<()> {
    let plans = discover(db_pool, config, &[]).await?;
    let scopes = scopes(&mut *db_pool.acquire().await?, &plans)
        .await?
        .into_iter()
        .map(|scope| Ok((scope.key()?, scope)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let Some(scope) = scopes
        .get(&request.scope)
        .filter(|scope| scope.lane == request.lane)
    else {
        return Ok(());
    };
    let bodies = scope.bodies();
    let (expected, generation, last) = {
        let mut conn = db_pool.acquire().await?;
        let key = request.scope.to_hex();
        let last: Option<(Option<String>, i64, Option<Vec<u8>>)> = sqlx::query_as(
            "SELECT input_digest, next_due, checkpoint FROM model_calibration_schedule WHERE scope = ?",
        ).bind(&key).fetch_optional(&mut *conn).await?;
        (
            current(&mut conn, scope, &bodies).await?,
            generations(&mut conn, scope.lane, &bodies).await?,
            last,
        )
    };
    let now = now_unix();
    let due = now + config.calibration_interval.clamp(1, 604_800);
    let mut pools = Vec::new();
    let mut targets = BTreeMap::new();
    let mut families = Vec::new();
    let experimental = scope.lane == CalibrationLane::Experimental;
    for (id, (plan, members)) in &scope.members {
        if experimental
            && members
                .iter()
                .all(|member| !matches!(member.scope, EvidenceScope::Experimental))
        {
            continue;
        }
        let target = if scope.lane == CalibrationLane::Experimental {
            plan.head
                .as_ref()
                .expect("experimental scopes pin existing targets")
                .target
                .clone()
        } else {
            FamilyTargetId {
                family: id.clone(),
                version: TargetVersion::new(1).expect("nonzero"),
            }
        };
        let family = if scope.lane == CalibrationLane::Experimental {
            let snapshot =
                load_target_snapshot(db_pool, config, &plan.family, target.version).await?;
            FamilyData::pinned(target.clone(), snapshot.look)
        } else {
            free_family(target.clone(), None)
        };
        families.push(family);
        for member in members {
            if experimental && !matches!(member.scope, EvidenceScope::Experimental) {
                continue;
            }
            if TransformDir::new(&config.transforms)
                .load_optional(&member.body)?
                .is_none()
            {
                settle_calibration(
                    db_pool,
                    ownership,
                    request,
                    &generation,
                    due,
                    CalibrationSettlement::Waiting(CalibrationWait::InputTransform),
                )
                .await?;
                return Ok(());
            }
            let pool = eligible_native_only(
                &crate::pool::build(
                    db_pool,
                    config,
                    &member.body,
                    &plan.family,
                    &member.realization,
                    &member.scope,
                )
                .await?,
            );
            targets.insert(member.realization.clone(), target.clone());
            pools.push(((*member).clone(), pool));
        }
    }
    if admitted_scoring_pending(db_pool, pools.iter().map(|(member, pool)| (member, pool))).await? {
        settle_calibration(
            db_pool,
            ownership,
            request,
            &generation,
            now_unix() + FIT_RETRY_DELAY_SECONDS,
            CalibrationSettlement::Waiting(CalibrationWait::QualifiedScoring),
        )
        .await?;
        return Ok(());
    }
    let scores = apply_consistency_scores(db_pool, &mut pools).await?;
    admit_calibration_pools(&mut pools)?;
    let identity = crate::pool::HoldoutIdentity::load(&mut *db_pool.acquire().await?).await?;
    let partitions = pools
        .iter()
        .map(|(member, pool)| {
            Ok((
                (member.body.clone(), member.realization.clone()),
                reserved_partition(pool, &identity)?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    if !experimental {
        let (_, root) = crate::body::published_snapshot(db_pool, config).await?;
        let mut conn = db_pool.acquire().await?;
        for (plan, _) in scope.members.values() {
            let inventory = native_holdout_inventory(
                pools
                    .iter()
                    .filter(|(_, pool)| pool.look == plan.family)
                    .map(|(_, pool)| pool),
                &identity,
                &partitions,
            )?;
            let names = body_display_names(&root, &plan.members);
            note_missing_capture_groups(
                &mut conn,
                &plan.family_id,
                &plan.members,
                &names,
                &inventory,
                now,
            )
            .await?;
        }
    }
    let training = pools
        .iter()
        .map(|(member, pool)| {
            training_pool(
                pool,
                &partitions[&(member.body.clone(), member.realization.clone())],
            )
        })
        .collect::<Result<Vec<_>>>()?;
    if training.iter().all(|pool| pool.images.is_empty()) {
        settle_calibration(
            db_pool,
            ownership,
            request,
            &generation,
            due,
            CalibrationSettlement::Waiting(CalibrationWait::NativeEvidence),
        )
        .await?;
        return Ok(());
    }
    let fit_options = fit_options(config);
    let mut modes = body_modes_for_pools(&training)?;
    let trust = TrustParams {
        support_sigma_exit: fit_options.support_sigma_exit,
        ..TrustParams::default()
    };
    let roots = roots::load_family(&training, &scores)?;
    let weighted = weights::weigh_family(&training, &trust, &roots.weights, &scores)?;
    let contributors = weights::family_contributor_index(&training, &scores);
    let participating = pools
        .iter()
        .filter(|(_, pool)| !weighted.body_entries_native(pool).is_empty())
        .map(|(member, _)| (member.body.clone(), member.realization.clone()))
        .collect();
    let mut lineage = if experimental {
        Lineage::default()
    } else {
        load_lineage(db_pool, config, &pools, &participating).await?
    };
    rebind_lineage_modes(&mut lineage, &mut modes)?;
    let BuiltBodies {
        bodies: mut data,
        mut modes,
        admitted,
        control,
    } = build_bodies(
        &pools,
        &weighted,
        &contributors,
        &targets,
        &partitions,
        &modes,
    )?;
    drop(weighted);
    if data.iter().map(|body| &body.id).ne(bodies.iter())
        || families.iter().any(|family| {
            !data
                .iter()
                .flat_map(|body| &body.realizations)
                .any(|realization| realization.target == family.target)
        })
    {
        settle_calibration(
            db_pool,
            ownership,
            request,
            &generation,
            due,
            CalibrationSettlement::Waiting(CalibrationWait::NativeEvidence),
        )
        .await?;
        return Ok(());
    }
    let designation = if experimental {
        None
    } else {
        component_designation(db_pool, bodies.iter()).await?
    };
    let mut chart_illuminants = Vec::new();
    let mut evidence = EvidenceMembership::default();
    let mut dependencies = Vec::new();
    let mut observed =
        crate::pool::EvidenceObservation::merge(pools.iter().map(|(_, pool)| &pool.observation))?;
    for body in &mut data {
        let mut seen = BTreeSet::new();
        for (member, pool) in pools.iter().filter(|(member, _)| member.body == body.id) {
            for chart in pool
                .charts
                .iter()
                .filter(|chart| !chart.holdout_unit(&identity, &member.body).is_reserved())
            {
                if !seen.insert(chart.group.clone()) {
                    continue;
                }
                body.charts.push(chart.session.clone());
                chart_illuminants.push((
                    chart.image.clone(),
                    ChartIlluminant::EstimatedAsShotWhiteBalance(chart.session.cct()),
                ));
                evidence.blobs.push(EvidenceBlob {
                    image: chart.image.clone(),
                    samples_hash: chart.samples_hash,
                    role: StoredEvidenceRole::Training,
                });
                evidence.groups.push(model_store::EvidenceGroup {
                    group: chart.group.clone(),
                    role: StoredEvidenceRole::Training,
                });
                evidence.roles.push(model_store::EvidenceRoleAssignment {
                    contribution: chart.contribution.clone(),
                    role: StoredEvidenceRole::Training,
                });
                dependencies.extend([
                    DependencyRef::required(
                        DependencyKind::Image,
                        DependencyTarget::image(&chart.image),
                    ),
                    DependencyRef::required(
                        DependencyKind::Contribution,
                        DependencyTarget::contribution(&chart.contribution),
                    ),
                    DependencyRef::required(
                        DependencyKind::Standing,
                        DependencyTarget::standing(&chart.standing),
                    ),
                    DependencyRef::required(
                        DependencyKind::IdentityResolution,
                        DependencyTarget::identity_resolution(
                            &IdentityResolutionRef::new(chart.standing.as_str())
                                .map_err(|error| WorkerError::Data(error.to_string()))?,
                        ),
                    ),
                ]);
                if let Some(admission) = &chart.admission {
                    dependencies.push(DependencyRef::required(
                        DependencyKind::RootAdmission,
                        DependencyTarget::root_admission(admission),
                    ));
                }
            }
        }
    }
    if let Some(designation) = &designation {
        apply_designation(
            db_pool,
            config,
            designation,
            &mut lineage,
            &data,
            &mut modes,
        )
        .await?;
    }
    let mut options = hier_options(config, &lineage, &data, None, BodyPin::Free);
    options.capture_gauges = prior_capture_gauges(db_pool, config, &expected, &modes).await?;
    let input = HierInput {
        families,
        bodies: data,
    };
    bind_firmware_references(
        db_pool,
        config,
        &mut options,
        &input,
        pools.iter().map(|(member, pool)| {
            (
                scope.members[&targets[&member.realization].family].0,
                member,
                pool,
            )
        }),
    )
    .await?;
    let fit_rows: BTreeSet<_> = admitted.iter().map(|row| row.image).collect();
    let mut used_pools = Vec::new();
    for (member, pool) in &pools {
        let mut used = training_pool(
            pool,
            &partitions[&(member.body.clone(), member.realization.clone())],
        )?;
        used.images
            .retain(|image| fit_rows.contains(&image.image.id));
        let membership = membership(
            &used,
            &partitions[&(member.body.clone(), member.realization.clone())],
        )?;
        evidence.blobs.extend(membership.blobs);
        evidence.roles.extend(membership.roles);
        evidence.groups.extend(membership.groups);
        used_pools.push((member.clone(), used));
    }
    for (plan, members) in scope.members.values() {
        if experimental
            && members
                .iter()
                .all(|member| !matches!(member.scope, EvidenceScope::Experimental))
        {
            continue;
        }
        dependencies.extend(target_dependencies(
            config,
            plan,
            &used_pools,
            &roots,
            observed.snapshot_version.get(),
            &fit_options,
            &partitions,
            BodyStateStage::Native,
            EvidenceDependencyPartition::Training,
        )?);
        if experimental {
            dependencies.push(DependencyRef::required(
                DependencyKind::FamilyVersion,
                DependencyTarget::family_version(&plan.head.as_ref().expect("pinned head").target),
            ));
        }
    }
    dependencies.sort();
    dependencies.dedup();
    crate::pool::complete_observation(db_pool, &mut observed, &dependencies).await?;
    let schemas: BTreeMap<_, _> = pools
        .iter()
        .map(|(member, pool)| {
            (
                &member.body,
                Sha256Hex::from_bytes(
                    Sha256::digest(pool.resources.schema.source().as_bytes()).into(),
                ),
            )
        })
        .collect();
    let generations = observed.snapshot_for(&dependencies)?;
    let governed = generations
        .iter()
        .filter(|row| {
            !matches!(
                row.dependency.kind,
                DependencyKind::Schema | DependencyKind::EffectiveOptions
            )
        })
        .collect::<Vec<_>>();
    let work_budget = std::mem::replace(&mut options.fit.sweep_budget, 0.0);
    let native_digest = native_stage_digest(&input, &options);
    options.fit.sweep_budget = work_budget;
    let mut body_evidence: BTreeMap<_, model_store::CalibrationBodyEvidence> = scope
        .bodies()
        .into_iter()
        .map(|body| (body, Default::default()))
        .collect();
    for (member, pool) in &used_pools {
        if !pool.images.is_empty() {
            body_evidence
                .get_mut(&member.body)
                .expect("scoped body")
                .families
                .insert(targets[&member.realization].family.clone());
        }
    }
    for (member, pool) in &used_pools {
        let evidence = body_evidence.get_mut(&member.body).expect("scoped body");
        evidence.alternative_sims.extend(
            pool.resources
                .schema
                .epochs
                .iter()
                .filter(|epoch| epoch.id == member.realization.epoch.get())
                .flat_map(|epoch| &epoch.native_sims)
                .filter(|sim| !sim.monochrome && !evidence.families.contains(&sim.look))
                .map(|sim| sim.key.clone()),
        );
    }
    let fingerprint = CalibrationFingerprint {
        scope: request.scope,
        native: native_digest,
        modes: &modes,
        contributors: &observed.native_contributors,
        governed,
        schemas,
        body_evidence: &body_evidence,
    }
    .digest(designation.as_ref())?;
    let fingerprint_hex = fingerprint.to_hex();
    let numerical_scope = NumericalScope::Calibration(request.scope);
    if numerical_scope
        .blocked(&mut *db_pool.acquire().await?, fingerprint)
        .await?
    {
        settle_calibration(
            db_pool,
            ownership,
            request,
            &generation,
            due,
            CalibrationSettlement::Stalled(&fingerprint_hex),
        )
        .await?;
        return Ok(());
    }
    let bound = if let Some(id) = expected.iter().next().filter(|_| expected.len() == 1) {
        let mut conn = db_pool.acquire().await?;
        model_store::calibration_members(&mut conn, *id).await? == scope.members()
            && model_store::calibration_pin_health(&mut conn, *id).await?
                == CalibrationPinHealth::Current
    } else {
        false
    };
    if let Some((Some(previous), _, None)) = &last
        && previous == &fingerprint_hex
        && bound
    {
        settle_calibration(
            db_pool,
            ownership,
            request,
            &generation,
            due,
            CalibrationSettlement::Certified(&fingerprint_hex),
        )
        .await?;
        return Ok(());
    }
    if let Some((Some(previous), _, Some(checkpoint))) = &last
        && previous == &fingerprint_hex
    {
        options.resume = Some(serde_json::from_slice(checkpoint)?);
    }
    let fit = if experimental {
        fit_experimental_body_calibration(&input, &options)
    } else {
        fit_calibration_release(&input, &options)
    };
    let fit = match fit {
        Ok(NativeAttempt::Certified(fit)) => fit,
        Ok(NativeAttempt::NotFitted(not_fitted)) => {
            let mut tx = model_store::begin_immediate(db_pool).await?;
            let now = now_unix();
            if !lease_current(&mut tx, ownership, now).await?
                || current(&mut tx, scope, &bodies).await? != expected
                || !model_store::execution_current(
                    &mut tx,
                    lease(ownership, &ownership.server_id()),
                    &source_identity::sources().storage(),
                    &dependencies,
                    &generations,
                )
                .await?
            {
                return Ok(());
            }
            for parameters in &not_fitted.realizations {
                record_pinned_eligibility(
                    &mut tx,
                    model_store::PinnedFitOutcome {
                        subject: &parameters.id,
                        target: &parameters.target,
                        scope: looklab_schema::PinnedFitScope::ExperimentalCalibration,
                        fit_digest: fingerprint,
                        waiting: Some(not_fitted.reason),
                        completed: true,
                        created_at: now,
                    },
                    &control,
                    &parameters.capture_eligibility,
                )
                .await?;
            }
            numerical_scope.clear(&mut tx).await?;
            record_calibration_schedule(
                &mut tx,
                request,
                &generation,
                due,
                CalibrationSettlement::NotFitted(&fingerprint_hex),
            )
            .await?;
            tx.commit().await?;
            return Ok(());
        }
        Err(error) if crate::error::terminal_fit_error(&error) => {
            let mut tx = model_store::begin_immediate(db_pool).await?;
            let now = now_unix();
            if lease_current(&mut tx, ownership, now).await?
                && current(&mut tx, scope, &bodies).await? == expected
            {
                numerical_scope.clear(&mut tx).await?;
                let previous = model_store::latest_certified_calibration(
                    &mut tx,
                    scope.lane,
                    &scope.members(),
                )
                .await?;
                numerical_scope
                    .record(
                        &mut tx,
                        fingerprint,
                        scope.members.values().flat_map(|(_, members)| {
                            members.iter().map(|member| member_key(member))
                        }),
                        BlockerDetails {
                            failure: None,
                            dependencies: &dependencies,
                            previous_calibration: previous,
                        },
                        now,
                    )
                    .await?;
                record_calibration_schedule(
                    &mut tx,
                    request,
                    &generation,
                    due,
                    CalibrationSettlement::Stalled(&fingerprint_hex),
                )
                .await?;
                tx.commit().await?;
            }
            return Err(error.into());
        }
        Err(error) => return Err(error.into()),
        Ok(NativeAttempt::Unfinished(state, progress)) => {
            let mut tx = model_store::begin_immediate(db_pool).await?;
            let now = now_unix();
            if !lease_current(&mut tx, ownership, now).await?
                || current(&mut tx, scope, &bodies).await? != expected
            {
                return Ok(());
            }
            if experimental {
                for parameters in
                    looklab_fit::experimental_checkpoint_eligibility(&input, &options.fit, &state)
                {
                    record_pinned_eligibility(
                        &mut tx,
                        model_store::PinnedFitOutcome {
                            subject: &parameters.id,
                            target: &parameters.target,
                            scope: looklab_schema::PinnedFitScope::ExperimentalCalibration,
                            fit_digest: fingerprint,
                            waiting: None,
                            completed: false,
                            created_at: now,
                        },
                        &control,
                        &parameters.capture_eligibility,
                    )
                    .await?;
                }
            }
            numerical_scope.clear(&mut tx).await?;
            match progress {
                CheckpointProgress::Advanced { no_proposal } => {
                    if let Some(diagnostic) = no_proposal {
                        numerical_scope.log_advanced_no_proposal(diagnostic);
                    }
                    let checkpoint = serde_json::to_vec(&state)?;
                    record_calibration_schedule(
                        &mut tx,
                        request,
                        &generation,
                        now + FIT_RETRY_DELAY_SECONDS,
                        CalibrationSettlement::Uncertified(&fingerprint_hex, &checkpoint),
                    )
                    .await?;
                }
                CheckpointProgress::Stalled(failure) => {
                    let previous = model_store::latest_certified_calibration(
                        &mut tx,
                        scope.lane,
                        &scope.members(),
                    )
                    .await?;
                    numerical_scope
                        .record(
                            &mut tx,
                            fingerprint,
                            scope.members.values().flat_map(|(_, members)| {
                                members.iter().map(|member| member_key(member))
                            }),
                            BlockerDetails {
                                failure: Some(&failure),
                                dependencies: &dependencies,
                                previous_calibration: previous,
                            },
                            now,
                        )
                        .await?;
                    record_calibration_schedule(
                        &mut tx,
                        request,
                        &generation,
                        due,
                        CalibrationSettlement::Stalled(&fingerprint_hex),
                    )
                    .await?;
                }
            }
            tx.commit().await?;
            return Ok(());
        }
    };
    let gauge = &fit.pin.gauge;
    let gauge_body = UploadBodyId::new(gauge.designated.as_str())
        .map_err(|err| WorkerError::Data(err.to_string()))?;
    let gauge_binding = store_binding(
        config,
        &serde_json::to_vec(&GaugeArtifact {
            designated: gauge_body.clone(),
            exposure_mode: gauge.exposure_mode.0,
            wb_mode: gauge.wb_mode.0,
            inventory: Some(modes[&gauge_body].clone()),
            anchored_delta: gauge.anchored_delta,
            gauge: gauge_value(&fit.pin.bodies, gauge),
            convention: GaugeConvention::Relative,
        })?,
        ArtifactRole::Gauge,
    )?;
    let mut body_pins = BTreeMap::new();
    for body in &fit.pin.bodies {
        let profile = TransformDir::new(&config.transforms).snapshot(&body.id)?;
        let hash = db::hex(&Sha256::digest(&profile));
        let profile_id =
            ProfileId::new(&hash).map_err(|error| WorkerError::Data(error.to_string()))?;
        let edge = DependencyRef::required(
            DependencyKind::Profile,
            DependencyTarget::profile(&profile_id, body.transform.version().get()),
        );
        if !dependencies.contains(&edge) {
            return Err(WorkerError::Data(format!(
                "{} profile changed during calibration",
                body.id
            )));
        }
        let params = match_params(
            &body.id,
            MatchStage::Published,
            &body.transform,
            &body.exposure,
            &body.wb,
            &modes[&body.id],
        )?;
        body_pins.insert(
            body.id.clone(),
            CalibrationBodyPins {
                schema: PublishedSchemaSnapshot::new(
                    body.id.clone(),
                    observed.snapshot_version.get(),
                ),
                input_transform_version: looklab_publish::InputTransformVersion::new(
                    body.transform.version().get(),
                )?,
                artifacts: BodyStatePins {
                    profile: Some(store_binding(
                        config,
                        &profile,
                        ArtifactRole::CalibrationProfile,
                    )?),
                    input_transform: store_binding(
                        config,
                        &serde_json::to_vec(&body.transform)?,
                        ArtifactRole::InputTransform,
                    )?,
                    body_params: store_binding(
                        config,
                        &serde_json::to_vec(&params)?,
                        ArtifactRole::BodyRealizationParams,
                    )?,
                    gauge: gauge_binding,
                },
            },
        );
    }
    let sigma = contributor_noise(&contributors, &fit.pin.log_sigma);
    let mut captures = fit.captures;
    captures.sort_unstable_by_key(|capture| capture.id);
    let capture_ids: Vec<_> = captures.iter().map(|capture| capture.id).collect();
    if captures.iter().any(|capture| {
        ![capture.exposure, capture.wb_log_r, capture.wb_log_b]
            .into_iter()
            .chain(capture.covariance.into_iter().flatten())
            .all(f64::is_finite)
    }) {
        return Err(WorkerError::Data(
            "nonfinite calibration capture nuisance".to_owned(),
        ));
    }
    let payload = StoredCalibration {
        pin: fit.pin,
        modes,
        sigma,
        aliases: observed.native_contributors.clone(),
        captures,
        origin_sets: fit.origin_sets,
        capture_gauges: fit.capture_gauges,
        firmware_references: options.firmware_references.into_iter().collect(),
        chart_illuminants,
    };
    let payload = store_binding(
        config,
        &serde_json::to_vec(&payload)?,
        ArtifactRole::PinnedFitInputs,
    )?
    .sha256;
    let upper = fit
        .certificate
        .bounds
        .ok_or_else(|| WorkerError::Data("calibration certificate has no upper bound".to_owned()))?
        .upper;
    let provenance = CalibrationProvenance {
        sources: source_identity::sources().storage(),
        effective_options: effective_options_digest(&fit_options)?,
        stationarity_upper: StationarityUpperNats::new(upper.get())?,
        gauge_designation: designation.map(|designation| designation.id),
    };
    let members = scope.members();
    let write = NewCalibrationVersion {
        lane: scope.lane,
        members: &members,
        bodies: &body_pins,
        body_evidence: &body_evidence,
        input_digest: CalibrationInputDigest(fingerprint),
        payload: CalibrationPayloadHash(payload),
        capture_ids: &capture_ids,
        provenance: &provenance,
        evidence: &evidence,
        dependencies: &dependencies,
    };
    let all = model_store::calibration_input_dependencies(&write)?
        .into_iter()
        .collect::<Vec<_>>();
    crate::pool::complete_observation(db_pool, &mut observed, &all).await?;
    let snapshot = observed.snapshot_for(&all)?;
    let mut tx = model_store::begin_immediate(db_pool).await?;
    let now = now_unix();
    if !lease_current(&mut tx, ownership, now).await?
        || current(&mut tx, scope, &bodies).await? != expected
    {
        return Ok(());
    }
    if experimental {
        for parameters in &fit.realizations {
            record_pinned_eligibility(
                &mut tx,
                model_store::PinnedFitOutcome {
                    subject: &parameters.id,
                    target: &parameters.target,
                    scope: looklab_schema::PinnedFitScope::ExperimentalCalibration,
                    fit_digest: fingerprint,
                    waiting: None,
                    completed: true,
                    created_at: now,
                },
                &control,
                &parameters.capture_eligibility,
            )
            .await?;
        }
    }
    let id = model_store::create_calibration_version(&mut tx, &write, &snapshot, now).await?;
    numerical_scope.clear(&mut tx).await?;
    record_calibration_schedule(
        &mut tx,
        request,
        &generation,
        due,
        CalibrationSettlement::Certified(&fingerprint_hex),
    )
    .await?;
    sqlx::query("UPDATE model_calibration_schedule SET ready_calibration_id = ? WHERE scope = ?")
        .bind(id.to_hex())
        .bind(request.scope.to_hex())
        .execute(&mut *tx)
        .await?;
    publish_ready_calibrations(&mut tx, request.scope, &scopes, now).await?;
    tx.commit().await?;
    Ok(())
}

async fn publish_ready_calibrations(
    conn: &mut sqlx::SqliteConnection,
    key: Sha256Hex,
    scopes: &BTreeMap<Sha256Hex, CalibrationScope<'_>>,
    now: i64,
) -> Result<()> {
    let lane = scopes[&key].lane;
    let mut overlapping = BTreeMap::new();
    for (key, scope) in scopes.iter().filter(|(_, scope)| scope.lane == lane) {
        overlapping.insert(*key, current(conn, scope, &scope.bodies()).await?);
    }
    let mut affected = BTreeSet::from([key]);
    let mut expected = overlapping[&key].clone();
    loop {
        let count = affected.len();
        for (key, bindings) in &overlapping {
            if !bindings.is_disjoint(&expected) && affected.insert(*key) {
                expected.extend(bindings);
            }
        }
        if count == affected.len() {
            break;
        }
    }
    let mut successors = BTreeSet::new();
    let mut staged = Vec::new();
    for key in &affected {
        let ready: Option<String> = sqlx::query_scalar(
            "SELECT ready_calibration_id FROM model_calibration_schedule WHERE scope = ?",
        )
        .bind(key.to_hex())
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
        let Some(ready) = ready else { return Ok(()) };
        let id = CalibrationVersionId::parse(&ready)
            .map_err(|error| WorkerError::Data(format!("staged calibration: {error}")))?;
        if model_store::calibration_pin_health(conn, id).await? != CalibrationPinHealth::Current {
            return Ok(());
        }
        for body in scopes[key].bodies() {
            let changed: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM model_calibration_pending
                WHERE lane = ? AND body = ? AND generation > consumed_generation)",
            )
            .bind(lane.as_str())
            .bind(body.as_str())
            .fetch_one(&mut *conn)
            .await?;
            if changed {
                return Ok(());
            }
        }
        successors.insert(id);
        staged.push((*key, id));
    }
    if expected != successors {
        if !model_store::replace_current_calibrations(conn, lane, &expected, &successors).await? {
            return Err(WorkerError::Data(
                "current calibration component changed".to_owned(),
            ));
        }
        crate::bounties::sync_calibration_requests(conn, expected.union(&successors).copied(), now)
            .await?;
        for (key, id) in &staged {
            fan_out_calibration(conn, &scopes[key], *id, now).await?;
        }
    }
    for key in affected {
        sqlx::query(
            "UPDATE model_calibration_schedule SET ready_calibration_id = NULL WHERE scope = ?",
        )
        .bind(key.to_hex())
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn fan_out_calibration(
    conn: &mut sqlx::SqliteConnection,
    scope: &CalibrationScope<'_>,
    id: CalibrationVersionId,
    now: i64,
) -> Result<()> {
    for (plan, members) in scope.members.values() {
        if scope.lane == CalibrationLane::Experimental
            && members
                .iter()
                .any(|member| matches!(member.scope, EvidenceScope::Experimental))
        {
            for member in members {
                let subject = member_key(member);
                let generation = model_store::note_evidence_arrival(conn, &subject, now).await?;
                mark_dispatched(conn, &subject, generation).await?;
                enqueue_once(
                    conn,
                    &JobPayload::RealizationFit(RealizationJob {
                        target: plan.head.as_ref().expect("pinned target").target.clone(),
                        subject,
                        generation,
                        phase: RealizationPhase::Native,
                    }),
                    now,
                )
                .await?;
            }
        } else {
            let subject = SubjectKey::for_family(&plan.family_id);
            let generation = model_store::note_evidence_arrival(conn, &subject, now).await?;
            mark_dispatched(conn, &subject, generation).await?;
            enqueue_once(
                conn,
                &JobPayload::FamilyUpdate(FamilyJob {
                    family: plan.family_id.clone(),
                    calibration: id,
                    generation,
                    force: false,
                }),
                now,
            )
            .await?;
        }
    }
    Ok(())
}

enum CalibrationWait {
    InputTransform,
    NativeEvidence,
    QualifiedScoring,
}

enum CalibrationSettlement<'a> {
    Waiting(CalibrationWait),
    Uncertified(&'a str, &'a [u8]),
    Stalled(&'a str),
    NotFitted(&'a str),
    Certified(&'a str),
}

async fn settle_calibration(
    db_pool: &SqlitePool,
    ownership: &JobOwnership,
    request: &CalibrationJob,
    generation: &[(UploadBodyId, i64, i64)],
    due: i64,
    settlement: CalibrationSettlement<'_>,
) -> Result<()> {
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if lease_current(&mut tx, ownership, now_unix()).await? {
        record_calibration_schedule(&mut tx, request, generation, due, settlement).await?;
        tx.commit().await?;
    }
    Ok(())
}

async fn record_calibration_schedule(
    conn: &mut sqlx::SqliteConnection,
    request: &CalibrationJob,
    generation: &[(UploadBodyId, i64, i64)],
    due: i64,
    settlement: CalibrationSettlement<'_>,
) -> Result<()> {
    let due = if matches!(
        settlement,
        CalibrationSettlement::Stalled(_) | CalibrationSettlement::NotFitted(_)
    ) {
        i64::MAX
    } else {
        due
    };
    let settled = !matches!(settlement, CalibrationSettlement::Waiting(_));
    let (digest, checkpoint, waiting) = match settlement {
        CalibrationSettlement::Waiting(wait) => (
            None,
            None,
            Some(match wait {
                CalibrationWait::InputTransform => "input_transform",
                CalibrationWait::NativeEvidence => "native_evidence",
                CalibrationWait::QualifiedScoring => "qualified_scoring",
            }),
        ),
        CalibrationSettlement::Uncertified(digest, checkpoint) => {
            (Some(digest), Some(checkpoint), Some("uncertified"))
        }
        CalibrationSettlement::Stalled(digest) => (Some(digest), None, Some("uncertified")),
        CalibrationSettlement::NotFitted(digest) => (Some(digest), None, Some("native_evidence")),
        CalibrationSettlement::Certified(digest) => (Some(digest), None, None),
    };
    sqlx::query("INSERT INTO model_calibration_schedule (scope, input_digest, next_due, checkpoint, waiting_reason)
                 VALUES (?, ?, ?, ?, ?) ON CONFLICT(scope) DO UPDATE SET input_digest = excluded.input_digest,
                 next_due = excluded.next_due, checkpoint = excluded.checkpoint, waiting_reason = excluded.waiting_reason,
                 ready_calibration_id = NULL")
        .bind(request.scope.to_hex()).bind(digest).bind(due).bind(checkpoint).bind(waiting).execute(&mut *conn).await?;
    for (body, generation, _) in generation {
        let consumed = if settled { *generation } else { 0 };
        sqlx::query("UPDATE model_calibration_pending SET dispatched_generation = MAX(dispatched_generation, ?),
                    consumed_generation = MAX(consumed_generation, ?) WHERE body = ? AND lane = ?")
            .bind(generation).bind(consumed).bind(body.as_str()).bind(request.lane.as_str()).execute(&mut *conn).await?;
    }
    Ok(())
}

pub(super) fn align_modes(
    incoming: BTreeMap<UploadBodyId, BodyModes>,
    pinned: &BTreeMap<UploadBodyId, BodyModes>,
) -> BTreeMap<UploadBodyId, BodyModes> {
    incoming
        .into_iter()
        .map(|(body, incoming)| {
            let mut modes = pinned.get(&body).cloned().unwrap_or_default();
            for key in incoming.exposure.values() {
                ensure_exposure_key(&mut modes, key);
            }
            for key in incoming.wb.values() {
                ensure_wb_key(&mut modes, key);
            }
            (body, modes)
        })
        .collect()
}

pub(super) fn local_sigma(
    sigma: &ContributorNoise,
    contributors: &std::collections::HashMap<EffectiveContributorId, u32>,
) -> BTreeMap<ContributorId, f64> {
    contributors
        .iter()
        .filter_map(|(effective, index)| {
            sigma
                .get(effective)
                .map(|sigma| (ContributorId(*index), *sigma))
        })
        .collect()
}

pub(super) async fn body_versions<'a>(
    conn: &mut sqlx::SqliteConnection,
    calibration: CalibrationVersionId,
    bodies: impl IntoIterator<Item = &'a UploadBodyId>,
) -> Result<BTreeMap<UploadBodyId, PersistedBody>> {
    let mut versions = BTreeMap::new();
    for body in bodies {
        if versions.contains_key(body) {
            continue;
        }
        let Some(version) = model_store::calibration_body_state(conn, calibration, body).await?
        else {
            return Err(WorkerError::Data(format!(
                "{body} is not in calibration {calibration}"
            )));
        };
        let state = model_store::body_state(conn, body, version)
            .await?
            .ok_or_else(|| {
                WorkerError::Data(format!("body state for {body} in {calibration} is missing"))
            })?;
        let transform_version: u32 = sqlx::query_scalar(
            "SELECT input_transform_version FROM model_calibration_body_states WHERE calibration_id = ? AND body = ?",
        ).bind(calibration.to_hex()).bind(body.as_str()).fetch_one(&mut *conn).await?;
        versions.insert(
            body.clone(),
            PersistedBody {
                native: Some(version),
                published: version,
                gauge: state.pins.gauge.sha256,
                transform_version,
            },
        );
    }
    Ok(versions)
}

pub(super) async fn fan_out_family(
    conn: &mut sqlx::SqliteConnection,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    now: i64,
) -> Result<()> {
    for member in plan.members.iter().chain(&plan.nonmembers) {
        let subject = member_key(member);
        let generation = model_store::note_evidence_arrival(conn, &subject, now).await?;
        mark_dispatched(conn, &subject, generation).await?;
        enqueue_once(
            conn,
            &JobPayload::RealizationFit(RealizationJob {
                target: target.clone(),
                subject,
                generation,
                phase: if matches!(member.scope, EvidenceScope::Experimental) {
                    RealizationPhase::Native
                } else {
                    RealizationPhase::Recipe
                },
            }),
            now,
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn family_gauge_shift(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    plan: &FamilyPlan,
    designation: Option<&admin::GaugeDesignation>,
) -> Result<Option<GaugeShift>> {
    let (Some(head), Some(designation)) = (&plan.head, designation) else {
        return Ok(None);
    };
    let mut conn = db_pool.acquire().await?;
    let body = &designation.reference.body;
    let version = if let Some(pin) =
        model_store::family_calibration_pin(&mut conn, &head.target).await?
    {
        model_store::calibration_body_state(&mut conn, pin, body).await?
    } else {
        let version: Option<u32> = sqlx::query_scalar(
            "SELECT revision.body_state_version FROM model_realization_revisions revision
             JOIN model_body_states state ON state.body = revision.body AND state.version = revision.body_state_version
             WHERE revision.family = ? AND revision.target_version = ? AND revision.body = ?
               AND revision.estimator = 'component_joint' AND state.stage = 'native'
             ORDER BY revision.version DESC LIMIT 1",
        )
        .bind(head.target.family.as_str())
        .bind(i64::from(head.target.version.get()))
        .bind(body.as_str())
        .fetch_optional(&mut *conn)
        .await?;
        version.and_then(BodyStateVersion::new)
    };
    let Some(version) = version else {
        return Ok(None);
    };
    let Some(state) = model_store::body_state(&mut conn, body, version).await? else {
        return Ok(None);
    };
    let params = read_body_match_params(config, &state)?;
    let saved = load_saved_gauge(config, &state)?;
    let previous_reference = saved
        .inventory
        .exposure
        .get(&saved.gauge.exposure_mode)
        .zip(saved.inventory.wb.get(&saved.gauge.wb_mode))
        .map(|(exposure, wb)| admin::GaugeReference {
            body: UploadBodyId::new(saved.gauge.designated.as_str())
                .expect("valid designated body"),
            exposure_mode: exposure.clone(),
            wb_mode: wb.clone(),
        });
    Ok(Some(GaugeShift {
        previous_reference,
        delta_xi: params
            .exposure
            .iter()
            .find(|offset| offset.mode == designation.reference.exposure_mode)
            .map_or(0.0, |offset| offset.offset),
    }))
}

pub(super) async fn family_blocked(
    conn: &mut sqlx::SqliteConnection,
    family: &LookId,
    digest: Sha256Hex,
) -> Result<bool> {
    NumericalScope::Family(family).blocked(conn, digest).await
}

pub(super) async fn clear_family_blocker(
    conn: &mut sqlx::SqliteConnection,
    family: &LookId,
) -> Result<()> {
    NumericalScope::Family(family).clear(conn).await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn record_family_checkpoint(
    db_pool: &SqlitePool,
    ownership: &JobOwnership,
    plan: &FamilyPlan,
    request: &FamilyJob,
    state: HierState,
    progress: CheckpointProgress,
    dependencies: &[DependencyRef],
    fingerprint: Sha256Hex,
) -> Result<()> {
    let now = now_unix();
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if !lease_current(&mut tx, ownership, now).await?
        || family_pin(&mut tx, plan).await? != Some(request.calibration)
    {
        return Ok(());
    }
    let subject = SubjectKey::for_family(&plan.family_id);
    let scope = NumericalScope::Family(&plan.family_id);
    scope.clear(&mut tx).await?;
    match progress {
        CheckpointProgress::Advanced { no_proposal } => {
            if let Some(diagnostic) = no_proposal {
                scope.log_advanced_no_proposal(diagnostic);
            }
            let checkpoint = FitCheckpoint::new(serde_json::to_string(&StoredCheckpoint {
                state,
                inventories: BTreeMap::new(),
                input_fingerprint: Some(fingerprint),
            })?);
            model_store::record_fit_attempt(
                &mut tx,
                &subject,
                FAMILY_BLOCK,
                Some(&checkpoint),
                now,
            )
            .await?;
            let queued: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE kind = 'family_update' AND status = 'queued'
                 AND json_extract(payload, '$.family') = ? AND json_extract(payload, '$.calibration') = ?)",
            ).bind(plan.family_id.as_str()).bind(request.calibration.to_hex()).fetch_one(&mut *tx).await?;
            if !queued {
                let (kind, payload) = JobPayload::FamilyUpdate(request.clone()).encode()?;
                crate::jobs::insert_with_priority(
                    &mut tx,
                    &kind,
                    &payload,
                    now + FIT_RETRY_DELAY_SECONDS,
                    true,
                )
                .await?;
            }
        }
        CheckpointProgress::Stalled(failure) => {
            model_store::clear_fit_attempt(&mut tx, &subject).await?;
            scope
                .record(
                    &mut tx,
                    fingerprint,
                    std::iter::once(subject.clone()).chain(plan.members.iter().map(member_key)),
                    BlockerDetails {
                        failure: Some(&failure),
                        dependencies,
                        previous_calibration: None,
                    },
                    now,
                )
                .await?;
        }
    }
    ack_pending(&mut tx, &subject, request.generation, now).await?;
    tx.commit().await?;
    Ok(())
}

pub(crate) async fn fit_family_job(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    request: &FamilyJob,
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    let plans = discover(db_pool, config, &[]).await?;
    let Some(plan) = plans.iter().find(|plan| plan.family_id == request.family) else {
        return Ok(Vec::new());
    };
    {
        let mut conn = db_pool.acquire().await?;
        if family_pin(&mut conn, plan).await? != Some(request.calibration) {
            return Ok(Vec::new());
        }
        let subject = SubjectKey::for_family(&request.family);
        if consumed_generation(&mut conn, &subject).await? >= request.generation
            && model_store::fit_attempt(&mut conn, &subject)
                .await?
                .is_none()
        {
            return Ok(Vec::new());
        }
    }
    let (version, root) = crate::body::published_snapshot(db_pool, config).await?;
    let (outcomes, touched) =
        fit_pinned_family(db_pool, config, ownership, plan, request, version, &root).await?;
    discard_unselected_reservations(db_pool, &[plan]).await?;
    register_bundles(db_pool, config, ownership, &touched).await?;
    Ok(outcomes)
}

pub(crate) async fn fit_realization_job(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    request: &RealizationJob,
) -> Result<Vec<(UploadBodyId, LookSlug, RefitOutcome)>> {
    let plans = discover(db_pool, config, &[]).await?;
    let Some(plan) = plans
        .iter()
        .find(|plan| plan.family_id == request.target.family)
    else {
        return Ok(Vec::new());
    };
    let Some(head) = &plan.head else {
        return Ok(Vec::new());
    };
    let consumed = consumed_generation(&mut *db_pool.acquire().await?, &request.subject).await?;
    if head.target != request.target || consumed >= request.generation {
        return Ok(Vec::new());
    }
    let (version, root) = crate::body::published_snapshot(db_pool, config).await?;
    let fit = if let Some(member) = plan
        .members
        .iter()
        .find(|member| member_key(member) == request.subject)
    {
        (
            member,
            fit_recipe(
                db_pool,
                config,
                ownership,
                plan,
                &head.target,
                member,
                request.generation,
                version,
                &root,
            )
            .await?,
        )
    } else if let Some(member) = plan
        .nonmembers
        .iter()
        .find(|member| member_key(member) == request.subject)
    {
        (
            member,
            fit_pinned(
                db_pool,
                config,
                ownership,
                plan,
                &head.target,
                member,
                request.generation,
                request.phase,
                version,
                &root,
            )
            .await?,
        )
    } else {
        ack_subject_generation(db_pool, &request.subject, request.generation, now_unix()).await?;
        return Ok(Vec::new());
    };
    let (member, (outcome, touched)) = fit;
    register_bundles(db_pool, config, ownership, &touched).await?;
    let now = now_unix();
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if consumed_generation(&mut tx, &request.subject).await? >= request.generation {
        let pending = model_store::pending_generation(&mut tx, &request.subject).await?;
        enqueue_next_realization(&mut tx, &head.target, &request.subject, pending, now).await?;
    }
    tx.commit().await?;
    Ok(vec![(member.body.clone(), plan.family.clone(), outcome)])
}

#[allow(clippy::too_many_arguments)]
async fn fit_recipe(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    ownership: &JobOwnership,
    plan: &FamilyPlan,
    target: &FamilyTargetId,
    member: &ScopeMember,
    generation: PendingGeneration,
    snapshot_version: u64,
    snapshot_root: &std::path::Path,
) -> Result<(RefitOutcome, Vec<TouchedEpoch>)> {
    let subject = member_key(member);
    let (release, mut stored, fingerprint, support, endpoint) = {
        let mut conn = db_pool.acquire().await?;
        let Some(id) = model_store::family_calibration_pin(&mut conn, target).await? else {
            return Ok((RefitOutcome::Skipped, Vec::new()));
        };
        if model_store::calibration_pin_health(&mut conn, id).await?
            == CalibrationPinHealth::Unusable
        {
            return Ok((RefitOutcome::Skipped, Vec::new()));
        }
        let Some((release, stored)) = load(&mut conn, config, id).await? else {
            return Ok((RefitOutcome::Skipped, Vec::new()));
        };
        let Some((fingerprint, support, endpoint)) = sqlx::query_as::<_, (String, String, Option<Vec<u8>>)>(
            "SELECT native_fingerprint, previous_support, endpoint FROM model_family_native_endpoints
             WHERE family = ? AND target_version = ? AND calibration_id = ?",
        ).bind(target.family.as_str()).bind(i64::from(target.version.get())).bind(id.to_hex()).fetch_optional(&mut *conn).await? else {
            return Ok((RefitOutcome::Skipped, Vec::new()));
        };
        (release, stored, fingerprint, support, endpoint)
    };
    let mut pools = Vec::new();
    for scope in &plan.members {
        let pool = crate::pool::build(
            db_pool,
            config,
            &scope.body,
            &plan.family,
            &scope.realization,
            &scope.scope,
        )
        .await?;
        let pool = if scope.realization == member.realization {
            pool
        } else {
            eligible_native_only(&pool)
        };
        if !pool.images.is_empty() {
            pools.push((scope.clone(), pool));
        }
    }
    let scores = apply_consistency_scores(db_pool, &mut pools).await?;
    admit_calibration_pools(&mut pools)?;
    let Some((_, recipe_pool)) = pools
        .iter()
        .find(|(scope, _)| scope.realization == member.realization)
    else {
        ack_subject_generation(db_pool, &subject, generation, now_unix()).await?;
        return Ok((RefitOutcome::Skipped, Vec::new()));
    };
    if !recipe_pool
        .images
        .iter()
        .any(|row| row.is_eligible() && row.role == EvidenceRole::Recipe)
    {
        ack_subject_generation(db_pool, &subject, generation, now_unix()).await?;
        return Ok((RefitOutcome::Skipped, Vec::new()));
    }
    let identity = crate::pool::HoldoutIdentity::load(&mut *db_pool.acquire().await?).await?;
    let partitions = pools
        .iter()
        .map(|(scope, pool)| {
            Ok((
                (scope.body.clone(), scope.realization.clone()),
                reserved_partition(pool, &identity)?,
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let training = pools
        .iter()
        .map(|(scope, pool)| {
            training_pool(
                pool,
                &partitions[&(scope.body.clone(), scope.realization.clone())],
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let modes = align_modes(body_modes_for_pools(&training)?, &stored.modes);
    let native = training
        .iter()
        .map(eligible_native_only)
        .collect::<Vec<_>>();
    let native_pools = pools
        .iter()
        .map(|(scope, pool)| (scope.clone(), eligible_native_only(pool)))
        .collect::<Vec<_>>();
    let fit_options = fit_options(config);
    let roots = roots::load_family(&native, &scores)?;
    let mut contributors = weights::family_contributor_index(&native, &scores);
    let trust = TrustParams {
        support_sigma_exit: fit_options.support_sigma_exit,
        ..TrustParams::default()
    };
    let reserved = reserved_holdouts(
        &native_pools,
        &partitions,
        &identity,
        &modes,
        &trust,
        &roots.weights,
        &scores,
        &mut contributors,
    )?;
    let mut all_contributors: Vec<_> = weights::family_contributor_index(&training, &scores)
        .into_iter()
        .collect();
    all_contributors.sort_by_key(|(_, index)| *index);
    for (contributor, _) in all_contributors {
        let index = u32::try_from(contributors.len())
            .map_err(|_| WorkerError::Data("too many contributors".into()))?;
        contributors.entry(contributor).or_insert(index);
    }
    stored.pin.log_sigma = local_sigma(&stored.sigma, &contributors);
    let weighted = weights::weigh_family(&training, &trust, &roots.weights, &scores)?;
    let targets = pools
        .iter()
        .map(|(scope, _)| (scope.realization.clone(), target.clone()))
        .collect();
    let BuiltBodies {
        bodies, control, ..
    } = build_bodies(
        &pools,
        &weighted,
        &contributors,
        &targets,
        &partitions,
        &modes,
    )?;
    let family = FamilyData {
        target: target.clone(),
        mode: FamilyMode::Fit,
        previous_support: serde_json::from_str(&support)?,
    };
    let mut options = hier_options(config, &Lineage::default(), &bodies, None, BodyPin::Free);
    options.reserved_holdouts = reserved;
    let input = HierInput {
        families: vec![family],
        bodies,
    };
    bind_capture_pins(
        &mut options,
        &input,
        &stored.captures,
        &stored.origin_sets,
        &stored.capture_gauges,
    );
    bind_firmware_references(
        db_pool,
        config,
        &mut options,
        &input,
        pools.iter().map(|(member, pool)| (plan, member, pool)),
    )
    .await?;
    let Some((_, pins)) = load_pinned_fit_inputs(db_pool, config, target).await? else {
        return Ok((RefitOutcome::Skipped, Vec::new()));
    };
    if options
        .firmware_references
        .iter()
        .any(|(subject, reference)| !pins.firmware_reference_matches(subject, Some(reference)))
    {
        let mut tx = model_store::begin_immediate(db_pool).await?;
        queue_firmware_family_update(&mut tx, plan, now_unix()).await?;
        tx.commit().await?;
        return Ok((
            RefitOutcome::Unavailable(
                "waiting for the family update to pin the firmware reference".to_owned(),
            ),
            Vec::new(),
        ));
    }
    let native_subjects: BTreeSet<_> = input
        .bodies
        .iter()
        .flat_map(|body| &body.realizations)
        .filter(|realization| {
            realization
                .images
                .iter()
                .any(|tag| tag.image.intent == ImageIntent::Native)
        })
        .map(|realization| &realization.id)
        .collect();
    let native_fingerprint = format!(
        "{}/{}",
        release.id,
        standalone_family_fingerprint(
            plan,
            &native_pools,
            &native,
            &roots,
            &scores,
            &fit_options,
            &identity,
        )
        .map(|fingerprint| firmware_reference_fingerprint(
            &fingerprint,
            options
                .firmware_references
                .iter()
                .filter(|(subject, _)| native_subjects.contains(subject))
        ))?
    );
    if native_fingerprint != fingerprint {
        tracing::debug!(target = %target.to_key(), "recipe native inputs differ from the family endpoint");
        return Ok((RefitOutcome::Skipped, Vec::new()));
    }
    let recipe_fingerprint = with_recipe_evidence(&fingerprint, plan, &pools, &scores)?;
    {
        let mut conn = db_pool.acquire().await?;
        if model_store::pool_fingerprint(&mut conn, &subject)
            .await?
            .as_deref()
            == Some(recipe_fingerprint.as_str())
        {
            ack_pending(&mut conn, &subject, generation, now_unix()).await?;
            return Ok((RefitOutcome::Skipped, Vec::new()));
        }
    }
    let settle_terminal = async || {
        let now = now_unix();
        let mut tx = model_store::begin_immediate(db_pool).await?;
        if lease_current(&mut tx, ownership, now).await? {
            model_store::record_pool_fingerprint(&mut tx, &subject, &recipe_fingerprint, now)
                .await?;
            ack_pending(&mut tx, &subject, generation, now).await?;
            tx.commit().await?;
        }
        Ok::<_, WorkerError>(())
    };
    let endpoint = match endpoint {
        Some(endpoint) => FamilyNativeEndpoint::from_bytes(&endpoint).map(Some),
        None => fit_family_update(&input, &options, &stored.pin).map(|fit| match fit {
            NativeAttempt::Certified(fit) => Some(fit.endpoint),
            NativeAttempt::Unfinished(_, _) | NativeAttempt::NotFitted(_) => None,
        }),
    };
    let endpoint = match endpoint {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => {
            settle_terminal().await?;
            return Ok((RefitOutcome::NotConverged(target.version.get()), Vec::new()));
        }
        Err(error) => {
            if crate::error::terminal_fit_error(&error) {
                settle_terminal().await?;
            }
            return Err(error.into());
        }
    };
    let fit = match fit_family_recipe(&input, &options, &stored.pin, &endpoint) {
        Ok(fit) => fit,
        Err(error) => {
            if crate::error::terminal_fit_error(&error) {
                settle_terminal().await?;
            }
            return Err(error.into());
        }
    };
    let Some(result) = fit
        .realizations
        .into_iter()
        .find(|result| result.parameters.id == member.realization)
    else {
        settle_terminal().await?;
        return Ok((RefitOutcome::Skipped, Vec::new()));
    };
    let now = now_unix();
    let snapshot = load_target_snapshot(db_pool, config, &plan.family, target.version).await?;
    let partition = &partitions[&(member.body.clone(), member.realization.clone())];
    let membership = membership(recipe_pool, partition)?;
    let mut dependencies = target_dependencies(
        config,
        plan,
        &pools,
        &roots,
        snapshot_version,
        &fit_options,
        &partitions,
        BodyStateStage::Native,
        EvidenceDependencyPartition::Training,
    )?;
    dependencies.extend(crate::pool::stage_dependencies(
        [recipe_pool],
        crate::pool::EvidenceStage::Published,
    ));
    dependencies.push(model_store::calibration_dependency(release.id));
    dependencies.sort();
    dependencies.dedup();
    let mut observation =
        crate::pool::EvidenceObservation::merge(pools.iter().map(|(_, pool)| &pool.observation))?;
    crate::pool::complete_observation(db_pool, &mut observation, &dependencies).await?;
    let observed = observation.snapshot_for(&dependencies)?;
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if !model_store::execution_current(
        &mut tx,
        lease(ownership, &ownership.server_id()),
        &source_identity::sources().storage(),
        &dependencies,
        &observed,
    )
    .await?
        || model_store::family_head(&mut tx, &plan.family_id)
            .await?
            .is_none_or(|head| head.target != *target)
        || model_store::calibration_pin_health(&mut tx, release.id).await?
            == CalibrationPinHealth::Unusable
    {
        return Ok((RefitOutcome::Skipped, Vec::new()));
    }
    let digest = Sha256Hex::parse(&recipe_fingerprint)
        .map_err(|error| WorkerError::Data(error.to_string()))?;
    let waiting = match &result.hold {
        Some(looklab_fit::hierarchical::RecipeHold::NotFitted(reason)) => Some(*reason),
        _ => None,
    };
    record_pinned_eligibility(
        &mut tx,
        model_store::PinnedFitOutcome {
            subject: &result.parameters.id,
            target: &result.parameters.target,
            scope: looklab_schema::PinnedFitScope::Recipe,
            fit_digest: digest,
            waiting,
            completed: waiting.is_some()
                || (result.hold.is_none() && result.parameters.recipe_fitted),
            created_at: now,
        },
        &control,
        &result.parameters.capture_eligibility,
    )
    .await?;
    if result.hold.is_some() || !result.parameters.recipe_fitted {
        tracing::debug!(
            target = %target.to_key(),
            hold = ?result.hold,
            certificate = ?result.certificate,
            "recipe fit not published"
        );
        model_store::record_pool_fingerprint(&mut tx, &subject, &recipe_fingerprint, now).await?;
        ack_pending(&mut tx, &subject, generation, now).await?;
        tx.commit().await?;
        return Ok((
            waiting.map_or(RefitOutcome::Skipped, RefitOutcome::NotFitted),
            Vec::new(),
        ));
    }
    let body_versions = body_versions(&mut tx, release.id, [&member.body]).await?;
    let body = &body_versions[&member.body];
    let parameters = result.parameters;
    let control = control
        .get(&member.realization)
        .cloned()
        .unwrap_or_default();
    let local_modes = result.local_modes.map(|local| {
        let modes = &modes[&member.body];
        RecipeLocalModes {
            exposure: local
                .exposure
                .iter()
                .filter_map(|offset| {
                    modes
                        .exposure
                        .get(&offset.mode)
                        .map(|mode| ExposureModeOffset {
                            mode: mode.clone(),
                            offset: offset.offset,
                        })
                })
                .collect(),
            wb: local
                .wb
                .iter()
                .filter_map(|(class, shift)| {
                    modes.wb.get(class).map(|mode| WbModeOffset {
                        mode: mode.clone(),
                        r: shift[0],
                        b: shift[1],
                    })
                })
                .collect(),
        }
    });
    let (crm, provenance) =
        published_control_response(parameters.model.clone(), &control, !control.is_empty());
    let covariance = crm
        .as_ref()
        .map(|crm| response_covariance_artifact(crm, result.response_covariance.as_ref()));
    let warm = RealizationWarmStart {
        clip_k: parameters.clip_k,
        nuisances: parameters.images,
        damping: parameters.damping,
        response: parameters.model,
        coefficients: Vec::new(),
    };
    let firmware = pins
        .firmware
        .iter()
        .filter(|(id, _)| id.family == plan.family_id && id.realization == member.realization)
        .map(|(id, shift)| (id.firmware.clone(), *shift))
        .collect::<Vec<_>>();
    let firmware_arms = pins
        .firmware_arms
        .iter()
        .filter(|(id, _)| id.family == plan.family_id && id.realization == member.realization)
        .map(|(id, arm)| (id.firmware.clone(), arm.clone()))
        .collect::<Vec<_>>();
    let safety = CandidateSafety {
        numerical: SafetyCheck::Passed,
        release_gates: SafetyCheck::Passed,
    };
    let revision = persist_one_revision(
        &mut tx,
        config,
        member,
        target,
        RealizationStage::Recipe,
        RealizationEstimator::FamilyUpdate,
        RealizationStatus::Candidate,
        safety,
        body.published,
        body.transform_version,
        body.gauge,
        &target_artifact_bindings(&snapshot.document),
        &warm,
        crm.as_ref(),
        covariance.as_ref(),
        provenance.as_ref(),
        StoredFitState {
            firmware: &pins.firmware,
            firmware_reference: parameters.firmware_reference.as_ref(),
            local_firmware: None,
            profiled_log_sigma: &pins.log_sigma,
            fit_rows: &control.fit_rows,
            response_coefficients: &warm.coefficients,
            pooled_cap: control.published_pooled_cap,
            recipe_local_modes: local_modes.as_ref(),
            capture_nuisances: &parameters.captures,
            native_not_fitted: parameters.native_not_fitted,
        },
        &membership,
        &dependencies,
        warm.clip_k,
        &firmware,
        (!firmware_arms.is_empty()).then_some(firmware_arms.as_slice()),
        parameters.sample_counts,
        now,
    )
    .await?;
    model_store::record_pinned_fit_publication(
        &mut tx,
        &subject,
        looklab_schema::PinnedFitScope::Recipe,
        digest,
        &RealizationRevisionId::for_version(&looklab_schema::BodyRealizationVersionId {
            realization: member.realization.clone(),
            version: revision,
            target: target.clone(),
        }),
    )
    .await?;
    let model_subject = ModelSubject::BodyRealization {
        realization: member.realization.clone(),
    };
    let candidate = ModelVersionId::BodyRealization {
        realization: looklab_schema::BodyRealizationVersionId {
            realization: member.realization.clone(),
            version: revision,
            target: target.clone(),
        },
    };
    schedule_candidate(&mut tx, &model_subject, &candidate, now).await?;
    model_store::record_pool_fingerprint(&mut tx, &subject, &recipe_fingerprint, now).await?;
    let anchor = model_store::subject_state(&mut tx, &SubjectKey::for_family(&plan.family_id))
        .await?
        .and_then(|state| state.anchor_revision);
    tx.commit().await?;
    select_experimental(
        db_pool, ownership, &subject, &candidate, target, generation, anchor, now,
    )
    .await?;
    ack_subject_generation(db_pool, &subject, generation, now).await?;
    Ok((
        RefitOutcome::Published(target.version.get()),
        vec![TouchedEpoch {
            body: member.body.clone(),
            epoch: member.realization.epoch.get(),
            snapshot_version,
            snapshot_root: snapshot_root.to_owned(),
            published_state_version: body.published,
        }],
    ))
}

pub(super) async fn conditional_calibration(
    conn: &mut sqlx::SqliteConnection,
    target: &FamilyTargetId,
    body: &UploadBodyId,
) -> Result<Option<CalibrationVersionId>> {
    if let Some(id) = model_store::family_calibration_pin(conn, target).await? {
        if model_store::calibration_pin_health(conn, id).await? == CalibrationPinHealth::Unusable {
            return Ok(None);
        }
        if model_store::calibration_body_state(conn, id, body)
            .await?
            .is_some()
        {
            return Ok(Some(id));
        }
    }
    model_store::current_calibration(conn, body, CalibrationLane::Experimental)
        .await
        .map_err(Into::into)
}

async fn check_body_resources(
    conn: &mut sqlx::SqliteConnection,
    config: &WorkerConfig,
    plans: &[FamilyPlan],
    now: i64,
) -> Result<()> {
    let bodies = plans
        .iter()
        .flat_map(|plan| plan.members.iter().chain(&plan.nonmembers))
        .map(|member| &member.body)
        .collect::<BTreeSet<_>>();
    let transforms = TransformDir::new(&config.transforms);
    for body in bodies {
        let rows: Vec<(u32, String)> = sqlx::query_as(
            "SELECT DISTINCT p.input_transform_version, s.profile_sha256
             FROM model_calibration_current c JOIN model_calibration_body_states p USING (calibration_id, body)
             JOIN model_body_states s ON s.body = p.body AND s.version = p.body_state_version
             WHERE c.body = ? AND s.profile_sha256 IS NOT NULL",
        ).bind(body.as_str()).fetch_all(&mut *conn).await?;
        if rows.is_empty() {
            continue;
        }
        let resolved = match transforms.load_with_bytes(body) {
            Ok((transforms, bytes)) => {
                Some((transforms.version(), db::hex(&Sha256::digest(bytes))))
            }
            Err(WorkerError::TransformUnavailable { .. }) => None,
            Err(error) => return Err(error),
        };
        for (version, hash) in rows {
            let dependency = if resolved.as_ref().is_none_or(|(found, _)| *found != version) {
                DependencyRef::required(
                    DependencyKind::Transform,
                    DependencyTarget::transform(body, version),
                )
            } else if resolved.as_ref().is_some_and(|(_, found)| found != &hash) {
                let profile =
                    ProfileId::new(&hash).map_err(|error| WorkerError::Data(error.to_string()))?;
                DependencyRef::required(
                    DependencyKind::Profile,
                    DependencyTarget::profile(&profile, version),
                )
            } else {
                continue;
            };
            let reason = if dependency.kind == DependencyKind::Transform {
                looklab_schema::InvalidationReason::TransformReinterpretation
            } else {
                looklab_schema::InvalidationReason::ProfileReinterpretation
            };
            let consumers = model_store::calibration_consumers(conn, &dependency).await?;
            let mut needed = false;
            for id in consumers.keys() {
                if model_store::calibration_pin_health(conn, *id).await?
                    != CalibrationPinHealth::Unusable
                {
                    needed = true;
                    break;
                }
            }
            if needed {
                model_store::invalidate(conn, &dependency, reason, now).await?;
            }
        }
    }
    Ok(())
}

async fn consumed_generation(
    conn: &mut sqlx::SqliteConnection,
    subject: &SubjectKey,
) -> Result<PendingGeneration> {
    let consumed: Option<i64> = sqlx::query_scalar(
        "SELECT generation FROM model_pending_consumption WHERE subject_key = ?",
    )
    .bind(subject.as_str())
    .fetch_optional(conn)
    .await?;
    Ok(PendingGeneration::new(
        consumed
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or(0),
    ))
}

async fn enqueue_next_realization(
    conn: &mut sqlx::SqliteConnection,
    target: &FamilyTargetId,
    subject: &SubjectKey,
    generation: PendingGeneration,
    now: i64,
) -> Result<()> {
    let consumed = consumed_generation(conn, subject).await?;
    let phases = model_store::pending_realization_phases(conn, subject).await?;
    let next = if let Some(phases) = phases {
        [
            (phases.native, RealizationPhase::Native),
            (phases.recipe, RealizationPhase::Recipe),
        ]
        .into_iter()
        .filter(|(pending, _)| *pending > consumed && *pending <= generation)
        .min_by_key(|(generation, _)| generation.get())
    } else {
        (generation > consumed).then_some((generation, RealizationPhase::Native))
    };
    if let Some((generation, phase)) = next {
        enqueue_once(
            conn,
            &JobPayload::RealizationFit(RealizationJob {
                target: target.clone(),
                subject: subject.clone(),
                generation,
                phase,
            }),
            now,
        )
        .await?;
    }
    Ok(())
}

async fn mark_dispatched(
    conn: &mut sqlx::SqliteConnection,
    subject: &SubjectKey,
    generation: PendingGeneration,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_fit_dispatched (subject_key, generation) VALUES (?, ?)
        ON CONFLICT(subject_key) DO UPDATE SET generation = MAX(generation, excluded.generation)",
    )
    .bind(subject.as_str())
    .bind(i64::try_from(generation.get()).unwrap_or(i64::MAX))
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pinned_waiting_outcome_maps_original_recipe_image_without_publishing() {
        use looklab_schema::{
            CaptureEligibility, CaptureUnusableReason, FitSampleCounts, NotFittedReason,
            PinnedFitScope, SampleExclusion, SampleExclusionReason, StartingNuisances,
        };
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("db.sqlite"))
            .await
            .unwrap();
        let credential = CredentialId::new();
        let contribution = ContributionId::new();
        let images = [
            ImageId::parse(&uuid::Uuid::new_v4().to_string()).unwrap(),
            ImageId::parse(&uuid::Uuid::new_v4().to_string()).unwrap(),
        ];
        let realization = BodyRealizationId {
            body: UploadBodyId::new("fujifilm/x-t5").unwrap(),
            epoch: ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new("classic_chrome").unwrap(),
        };
        let mut tx = model_store::begin_immediate(&pool).await.unwrap();
        sqlx::query(
            "INSERT INTO credentials
             (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
             VALUES (?, ?, '{}', 'seeder', '[]', 1.2, 0, 'active')",
        )
        .bind(credential.as_str())
        .bind(credential.as_str().as_bytes())
        .execute(&mut *tx)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO contributions
             (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, intent,
              body_id, firmware_version, sim_key, settings, status, created_at)
             VALUES (?, ?, x'00', x'00', 'pow', 'library', 'native', 'fujifilm/x-t5',
                     '1.0', 'classic_chrome', '[]', 'accepted', 0)",
        )
        .bind(contribution.as_str())
        .bind(credential.as_str())
        .execute(&mut *tx)
        .await
        .unwrap();
        for image in images {
            sqlx::query(
                "INSERT INTO contribution_images
                 (id, contribution_id, samples_hash, n_samples, meta, status)
                 VALUES (?, ?, ?, 2, '{}', 'accepted')",
            )
            .bind(image.as_str())
            .bind(contribution.as_str())
            .bind([1u8; 32].as_slice())
            .execute(&mut *tx)
            .await
            .unwrap();
        }
        let reason = NotFittedReason::NoUsableCapture;
        let eligibility = CaptureEligibility {
            image: 1,
            offered: 2,
            used: 0,
            excluded: SampleExclusion {
                reason: SampleExclusionReason::PinnedLookDomain,
                samples: 2,
            },
            unusable: Some(CaptureUnusableReason::StartingStateOutsidePinnedLookDomain),
            starting_nuisances: StartingNuisances {
                exposure: 0.5,
                wb_log_r: 0.0,
                wb_log_b: 0.0,
            },
        };
        let parameters = looklab_fit::hierarchical::RealizationParameters {
            id: realization.clone(),
            target: FamilyTargetId {
                family: LookId::new("classic-chrome").unwrap(),
                version: TargetVersion::new(1).unwrap(),
            },
            firmware_reference: None,
            clip_k: 0.03,
            images: vec![],
            captures: vec![],
            model: None,
            response_covariance: None,
            recipe_fitted: false,
            native_sample_counts: FitSampleCounts::pinned_look_domain(2, 0),
            sample_counts: FitSampleCounts::pinned_look_domain(2, 2),
            capture_eligibility: vec![
                CaptureEligibility {
                    image: 0,
                    used: 2,
                    unusable: None,
                    excluded: SampleExclusion {
                        samples: 0,
                        ..eligibility.excluded
                    },
                    ..eligibility.clone()
                },
                eligibility.clone(),
            ],
            not_fitted: Some(reason),
            native_not_fitted: None,
            damping: 0.0,
        };
        let control = BTreeMap::from([(
            realization,
            ControlEvidence {
                fit_rows: images.to_vec(),
                native_fit_rows: BTreeSet::from([images[0]]),
                ..Default::default()
            },
        )]);
        let digest = Sha256Hex::from_bytes([2; 32]);
        record_pinned_eligibility(
            &mut tx,
            model_store::PinnedFitOutcome {
                subject: &parameters.id,
                target: &parameters.target,
                scope: PinnedFitScope::Recipe,
                fit_digest: digest,
                waiting: Some(reason),
                completed: true,
                created_at: 1,
            },
            &control,
            &parameters.capture_eligibility,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let notices = model_store::pinned_capture_notices(&pool, None)
            .await
            .unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].image.as_str(), images[1].as_str());
        assert_eq!(notices[0].eligibility, eligibility);
        assert_eq!(notices[0].waiting, Some(reason));
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM model_realization_revisions")
                .fetch_one(&pool)
                .await
                .unwrap(),
            0
        );
    }

    struct PinnedFamilyFixture {
        _dir: tempfile::TempDir,
        config: WorkerConfig,
        pool: SqlitePool,
        family: LookId,
    }

    async fn pinned_family_fixture() -> PinnedFamilyFixture {
        let dir = tempfile::tempdir().unwrap();
        let mut config = WorkerConfig::new(dir.path().join("db.sqlite"), dir.path().join("blobs"));
        config.data = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        config.snapshot_dir = dir.path().join("community");
        config.transforms = dir.path().join("transforms");
        std::fs::create_dir_all(&config.transforms).unwrap();
        std::fs::create_dir_all(&config.blobs).unwrap();
        std::fs::write(
            config.transforms.join("fujifilm-x-t5.yaml"),
            "format: looklab-transform/1\nversion: 1\ncamera_to_xyz:\n  - [1.0, 0.0, 0.0]\n  - [0.0, 1.0, 0.0]\n  - [0.0, 0.0, 1.0]\n",
        )
        .unwrap();
        let pool = looklab_server::open_database(&config.db).await.unwrap();
        let family = LookId::new("classic-chrome").unwrap();
        let realization = BodyRealizationId {
            body: UploadBodyId::new("fujifilm/x-t5").unwrap(),
            epoch: ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new("classic_chrome").unwrap(),
        };
        let mut conn = pool.acquire().await.unwrap();
        model_store::register_subject(
            &mut conn,
            &ModelSubject::BodyRealization {
                realization: realization.clone(),
            },
            0,
        )
        .await
        .unwrap();
        model_store::register_subject(
            &mut conn,
            &ModelSubject::SharedFamily {
                family: family.clone(),
            },
            0,
        )
        .await
        .unwrap();
        let stored = StoredCalibration {
            pin: CalibrationPin {
                bodies: Vec::new(),
                gauge: ComponentGauge {
                    designated: looklab_body::BodyId::new(realization.body.as_str()).unwrap(),
                    exposure_mode: ExposureModeId(0),
                    wb_mode: WbModeClass(0),
                    anchored_delta: false,
                },
                log_sigma: BTreeMap::new(),
                joint_covariance: None,
            },
            modes: BTreeMap::new(),
            sigma: BTreeMap::new(),
            aliases: BTreeMap::new(),
            captures: Vec::new(),
            origin_sets: Vec::new(),
            firmware_references: Vec::new(),
            capture_gauges: Vec::new(),
            chart_illuminants: Vec::new(),
        };
        let hash = store_binding(
            &config,
            &serde_json::to_vec(&stored).unwrap(),
            ArtifactRole::PinnedFitInputs,
        )
        .unwrap()
        .sha256;
        let calibration = release_with_payload(
            &mut conn,
            CalibrationLane::Seed,
            BTreeSet::from([CalibrationMember {
                family: family.clone(),
                realization,
            }]),
            1,
            hash,
            &[],
        )
        .await;
        assert!(
            model_store::replace_current_calibrations(
                &mut conn,
                CalibrationLane::Seed,
                &BTreeSet::new(),
                &BTreeSet::from([calibration]),
            )
            .await
            .unwrap()
        );
        drop(conn);
        PinnedFamilyFixture {
            _dir: dir,
            config,
            pool,
            family,
        }
    }

    #[tokio::test]
    async fn stalled_family_reports_only_added_input_evidence() {
        use looklab_schema::{
            CertificateOrigin, CertificateTermination, Nats, NoProposalReason, NumericalBlock,
            StationarityBounds, StationarityCertificate, StationarityReport,
        };
        let PinnedFamilyFixture {
            _dir, pool, family, ..
        } = pinned_family_fixture().await;
        let mut conn = pool.acquire().await.unwrap();
        let credential = looklab_server::CredentialId::new();
        sqlx::query(
            "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
             VALUES (?, ?, '{}', 0)",
        )
        .bind(credential.as_str())
        .bind(credential.as_str().as_bytes())
        .execute(&mut *conn)
        .await
        .unwrap();
        let old = looklab_server::ContributionId::new();
        let new = looklab_server::ContributionId::new();
        let unrelated = looklab_server::ContributionId::new();
        for (id, uploaded_at) in [(&old, 10), (&new, 20), (&unrelated, 30)] {
            sqlx::query(
                "INSERT INTO contributions
                 (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, intent,
                  body_id, firmware_version, sim_key, settings, status, created_at)
                 VALUES (?, ?, x'00', x'00', 'pow', 'library', 'native',
                         'fujifilm/x-t5', '1.50', 'classic_chrome', '{}', 'accepted', ?)",
            )
            .bind(id.as_str())
            .bind(credential.as_str())
            .bind(uploaded_at)
            .execute(&mut *conn)
            .await
            .unwrap();
        }
        sqlx::query(
            "INSERT INTO look_versions (id, look, version, status, created_at)
             VALUES ('classic-chrome-1', 'classic-chrome', 1, 'published', 15)",
        )
        .execute(&mut *conn)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO model_dependencies (owner_kind, owner_id, kind, target, required, generation)
             VALUES ('family_head', 'classic-chrome@1', 'contribution', ?, 1, 0)",
        )
        .bind(old.as_str())
        .execute(&mut *conn)
        .await
        .unwrap();
        let dependencies = [&old, &new].map(|id| {
            DependencyRef::required(
                DependencyKind::Contribution,
                DependencyTarget::contribution(
                    &looklab_schema::ContributionRef::new(id.as_str()).unwrap(),
                ),
            )
        });
        let failure = NumericalFailure {
            block: NumericalBlock::Family(family.clone()),
            report: StationarityReport {
                origin: CertificateOrigin::FinalStage,
                certificate: StationarityCertificate::Unresolved {
                    termination: CertificateTermination::BoundNotDecisive,
                },
                bounds: Some(StationarityBounds {
                    lower: Nats::checked(0.0005).unwrap(),
                    upper: Nats::checked(0.002).unwrap(),
                }),
                work: None,
            },
            no_proposal: Some(JointNoProposal {
                component: 0,
                sweep: 8,
                reason: NoProposalReason::NoEligibleCandidate,
            }),
        };
        let digest = Sha256Hex::from_bytes([42; 32]);
        let audit_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        NumericalScope::Family(&family)
            .record(
                &mut conn,
                digest,
                [SubjectKey::for_family(&family)],
                BlockerDetails {
                    failure: Some(&failure),
                    dependencies: &dependencies,
                    previous_calibration: None,
                },
                40,
            )
            .await
            .unwrap();
        let audit_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM audit_log")
            .fetch_one(&mut *conn)
            .await
            .unwrap();
        assert_eq!(audit_before, audit_after);
        drop(conn);
        let catalog = looklab_schema::ManualCatalog {
            catalog_version: looklab_schema::MANUAL_CATALOG_VERSION,
            cameras: Vec::new(),
        };
        let queue = admin::mod_queue(&pool, looklab_server::Tier::Seeder, &catalog)
            .await
            .unwrap();
        let [notice] = queue.numerical_blockers.as_slice() else {
            panic!("expected one family blocker");
        };
        assert_eq!(notice.failure.as_ref(), Some(&failure));
        assert_eq!(notice.input_digest, digest);
        let [evidence] = notice.added_evidence.as_slice() else {
            panic!("expected only the added contribution");
        };
        assert_eq!(evidence.id.as_str(), new.as_str());
        assert_eq!(evidence.body.as_str(), "fujifilm/x-t5");
        assert_eq!(evidence.uploaded_at, 20);

        // A blocker written before joint diagnostics were introduced must still
        // expose its original certificate, without an inferred no-proposal cause.
        sqlx::query(
            "UPDATE model_numerical_blockers SET failure = json_remove(failure, '$.no_proposal')",
        )
        .execute(&pool)
        .await
        .unwrap();
        let queue = admin::mod_queue(&pool, looklab_server::Tier::Seeder, &catalog)
            .await
            .unwrap();
        let [notice] = queue.numerical_blockers.as_slice() else {
            panic!("expected one historical family blocker");
        };
        let historical = notice.failure.as_ref().unwrap();
        assert_eq!(historical.block, failure.block);
        assert_eq!(historical.report, failure.report);
        assert_eq!(historical.no_proposal, None);
    }

    #[tokio::test]
    async fn a_forced_family_update_is_not_dispatched_as_an_ordinary_update() {
        let PinnedFamilyFixture {
            _dir,
            config,
            pool,
            family,
        } = pinned_family_fixture().await;

        let look = LookSlug::new(family.as_str()).unwrap();
        dispatch(&pool, &config, &[], Some(&BTreeSet::from([look])))
            .await
            .unwrap();
        let automatically_queued = super::super::enqueue_pending(&pool, &config, now_unix())
            .await
            .unwrap();
        dispatch(&pool, &config, &[], None).await.unwrap();

        let mut updates = Vec::new();
        while let Some(claim) = crate::jobs::claim(&pool, 60, now_unix(), crate::jobs::Lane::Fit)
            .await
            .unwrap()
        {
            if let JobPayload::FamilyUpdate(job) = claim.payload().unwrap() {
                updates.push(job);
            }
            crate::jobs::complete(&pool, &claim.id, claim.attempts)
                .await
                .unwrap();
        }
        assert_eq!(updates.len(), 1, "family updates: {updates:?}");
        assert!(updates[0].force);
        assert_eq!(updates[0].family, family);
        assert!(automatically_queued.is_none());
    }

    async fn claim_family_job(pool: &SqlitePool) -> (crate::jobs::ClaimedJob, FamilyJob) {
        loop {
            let claim = crate::jobs::claim(pool, 60, now_unix(), crate::jobs::Lane::Fit)
                .await
                .unwrap()
                .unwrap();
            if let JobPayload::FamilyUpdate(job) = claim.payload().unwrap() {
                return (claim, job);
            }
            crate::jobs::complete(pool, &claim.id, claim.attempts)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn an_older_skipped_family_update_does_not_consume_a_forced_update() {
        let PinnedFamilyFixture {
            _dir,
            config,
            pool,
            family,
        } = pinned_family_fixture().await;
        let subject = SubjectKey::for_family(&family);
        let ordinary_generation = model_store::note_evidence_arrival(
            &mut pool.acquire().await.unwrap(),
            &subject,
            now_unix(),
        )
        .await
        .unwrap();
        dispatch(&pool, &config, &[], None).await.unwrap();
        let (ordinary_claim, ordinary) = claim_family_job(&pool).await;
        assert!(!ordinary.force);
        assert_eq!(ordinary.generation, ordinary_generation);

        let look = LookSlug::new(family.as_str()).unwrap();
        dispatch(&pool, &config, &[], Some(&BTreeSet::from([look])))
            .await
            .unwrap();
        let outcomes = fit_family_job(&pool, &config, &ordinary_claim.ownership(), &ordinary)
            .await
            .unwrap();
        assert!(matches!(
            outcomes.as_slice(),
            [(_, _, RefitOutcome::Unavailable(_))]
        ));
        crate::jobs::complete(&pool, &ordinary_claim.id, ordinary_claim.attempts)
            .await
            .unwrap();

        let (forced_claim, forced) = claim_family_job(&pool).await;
        assert!(forced.force);
        assert!(forced.generation > ordinary_generation);
        let outcomes = fit_family_job(&pool, &config, &forced_claim.ownership(), &forced)
            .await
            .unwrap();
        assert!(matches!(
            outcomes.as_slice(),
            [(_, _, RefitOutcome::Unavailable(_))]
        ));
    }

    #[tokio::test]
    async fn a_calibration_check_consumes_only_the_observed_body_generation() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("calibration.sqlite"))
            .await
            .unwrap();
        let body = UploadBodyId::new("fujifilm/x-t5").unwrap();
        let lane = CalibrationLane::Seed;
        let now = now_unix();
        let request = CalibrationJob {
            body: body.clone(),
            lane,
            scope: digest(&("scope", &body)).unwrap(),
            request: digest(&1).unwrap(),
        };
        let mut conn = pool.acquire().await.unwrap();
        model_store::note_calibration_change(&mut conn, &body, lane, now)
            .await
            .unwrap();
        let id = crate::jobs::enqueue(
            &pool,
            &JobPayload::CalibrationRelease(request.clone()),
            now - 1,
        )
        .await
        .unwrap();
        let claim = crate::jobs::claim(&pool, 60, now, crate::jobs::Lane::Fit)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(claim.id, id);
        let observed = generations(&mut conn, lane, &BTreeSet::from([body.clone()]))
            .await
            .unwrap();
        model_store::note_calibration_change(&mut conn, &body, lane, now)
            .await
            .unwrap();
        drop(conn);
        settle_calibration(
            &pool,
            &claim.ownership(),
            &request,
            &observed,
            now + 60,
            CalibrationSettlement::Certified(&request.request.to_hex()),
        )
        .await
        .unwrap();
        let pending: (i64, i64) = sqlx::query_as(
            "SELECT generation, consumed_generation
            FROM model_calibration_pending WHERE body = ? AND lane = ?",
        )
        .bind(body.as_str())
        .bind(lane.as_str())
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(pending, (2, 1));
    }

    #[tokio::test]
    async fn realized_recipe_work_survives_consumption_of_earlier_native_work() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("realization.sqlite"))
            .await
            .unwrap();
        let realization = BodyRealizationId {
            body: UploadBodyId::new("fujifilm/x-t5").unwrap(),
            epoch: ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new("provia").unwrap(),
        };
        let family = LookId::new("provia").unwrap();
        let target = FamilyTargetId {
            family,
            version: TargetVersion::new(1).unwrap(),
        };
        let subject = SubjectKey::for_realization(&realization);
        let mut conn = pool.acquire().await.unwrap();
        let native = model_store::note_evidence_arrival(&mut conn, &subject, 0)
            .await
            .unwrap();
        model_store::note_fit_evidence(&mut conn, &realization, None, 1)
            .await
            .unwrap();
        let pending = model_store::pending_generation(&mut conn, &subject)
            .await
            .unwrap();
        enqueue_next_realization(&mut conn, &target, &subject, pending, 0)
            .await
            .unwrap();
        let first = crate::jobs::claim(&pool, 60, 0, crate::jobs::Lane::Fit)
            .await
            .unwrap()
            .unwrap();
        let JobPayload::RealizationFit(job) = first.payload().unwrap() else {
            panic!("native job");
        };
        assert_eq!(
            (job.target, job.generation, job.phase),
            (target.clone(), native, RealizationPhase::Native)
        );
        ack_pending(&mut conn, &subject, native, 0).await.unwrap();
        crate::jobs::complete(&pool, &first.id, first.attempts)
            .await
            .unwrap();
        enqueue_next_realization(&mut conn, &target, &subject, pending, 0)
            .await
            .unwrap();
        let second = crate::jobs::claim(&pool, 60, 0, crate::jobs::Lane::Fit)
            .await
            .unwrap()
            .unwrap();
        let JobPayload::RealizationFit(job) = second.payload().unwrap() else {
            panic!("recipe job");
        };
        assert_eq!(
            (job.target, job.generation, job.phase),
            (target.clone(), pending, RealizationPhase::Recipe)
        );

        ack_pending(&mut conn, &subject, pending, 0).await.unwrap();
        crate::jobs::complete(&pool, &second.id, second.attempts)
            .await
            .unwrap();
        enqueue_next_realization(&mut conn, &target, &subject, pending, 0)
            .await
            .unwrap();
        assert!(
            crate::jobs::claim(&pool, 60, 0, crate::jobs::Lane::Fit)
                .await
                .unwrap()
                .is_none()
        );

        model_store::note_fit_evidence(&mut conn, &realization, None, 2)
            .await
            .unwrap();
        let changed = model_store::pending_generation(&mut conn, &subject)
            .await
            .unwrap();
        enqueue_next_realization(&mut conn, &target, &subject, changed, 0)
            .await
            .unwrap();
        let successor = crate::jobs::claim(&pool, 60, 0, crate::jobs::Lane::Fit)
            .await
            .unwrap()
            .unwrap();
        let JobPayload::RealizationFit(job) = successor.payload().unwrap() else {
            panic!("recipe successor");
        };
        assert_eq!(
            (job.target, job.generation, job.phase),
            (target, changed, RealizationPhase::Recipe)
        );
    }

    async fn release(
        conn: &mut sqlx::SqliteConnection,
        members: BTreeSet<CalibrationMember>,
        source: u8,
    ) -> CalibrationVersionId {
        release_with_payload(
            conn,
            CalibrationLane::Seed,
            members,
            source,
            Sha256Hex::from_bytes([source; 32]),
            &[],
        )
        .await
    }

    async fn release_with_payload(
        conn: &mut sqlx::SqliteConnection,
        lane: CalibrationLane,
        members: BTreeSet<CalibrationMember>,
        source: u8,
        payload: Sha256Hex,
        capture_ids: &[looklab_schema::CaptureId],
    ) -> CalibrationVersionId {
        let mut body_evidence = BTreeMap::<_, model_store::CalibrationBodyEvidence>::new();
        for member in &members {
            body_evidence
                .entry(member.realization.body.clone())
                .or_default()
                .families
                .insert(member.family.clone());
        }
        release_with_evidence(
            conn,
            lane,
            members,
            source,
            payload,
            capture_ids,
            &body_evidence,
        )
        .await
    }

    async fn release_with_evidence(
        conn: &mut sqlx::SqliteConnection,
        lane: CalibrationLane,
        members: BTreeSet<CalibrationMember>,
        source: u8,
        payload: Sha256Hex,
        capture_ids: &[looklab_schema::CaptureId],
        body_evidence: &BTreeMap<UploadBodyId, model_store::CalibrationBodyEvidence>,
    ) -> CalibrationVersionId {
        let hash = Sha256Hex::from_bytes([source; 32]);
        let bodies = members
            .iter()
            .map(|member| {
                let body = &member.realization.body;
                (
                    body.clone(),
                    CalibrationBodyPins {
                        schema: PublishedSchemaSnapshot::new(body.clone(), 1),
                        input_transform_version: looklab_publish::InputTransformVersion::new(1)
                            .unwrap(),
                        artifacts: BodyStatePins {
                            profile: None,
                            input_transform: ArtifactBinding {
                                sha256: hash,
                                role: ArtifactRole::InputTransform,
                            },
                            body_params: ArtifactBinding {
                                sha256: hash,
                                role: ArtifactRole::BodyRealizationParams,
                            },
                            gauge: ArtifactBinding {
                                sha256: hash,
                                role: ArtifactRole::Gauge,
                            },
                        },
                    },
                )
            })
            .collect();
        let sources = source_identity::sources().storage();
        model_store::sync_active_numerical_sources(conn, &sources, 0)
            .await
            .unwrap();
        let provenance = CalibrationProvenance {
            sources,
            effective_options: hash,
            stationarity_upper: StationarityUpperNats::new(0.0005).unwrap(),
            gauge_designation: if lane == CalibrationLane::Experimental {
                None
            } else {
                component_designation_conn(
                    conn,
                    members.iter().map(|member| &member.realization.body),
                )
                .await
                .unwrap()
                .map(|designation| designation.id)
            },
        };
        let write = NewCalibrationVersion {
            lane,
            members: &members,
            bodies: &bodies,
            body_evidence,
            input_digest: CalibrationInputDigest(hash),
            payload: CalibrationPayloadHash(payload),
            capture_ids,
            provenance: &provenance,
            evidence: &EvidenceMembership::default(),
            dependencies: &[],
        };
        let dependencies = model_store::calibration_input_dependencies(&write)
            .unwrap()
            .into_iter()
            .collect::<Vec<_>>();
        let snapshot = model_store::observe_dependency_snapshot(conn, &dependencies, 0)
            .await
            .unwrap();
        model_store::create_calibration_version(conn, &write, &snapshot, 0)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_superseded_gauge_pin_waits_for_the_new_calibration() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("gauge-pin.sqlite"))
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let body = UploadBodyId::new("fujifilm/x-t5").unwrap();
        let peer = UploadBodyId::new("fujifilm/x-t4").unwrap();
        let realization = |body: &UploadBodyId, sim| BodyRealizationId {
            body: body.clone(),
            epoch: ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new(sim).unwrap(),
        };
        let family = LookId::new("classic-chrome").unwrap();
        let plan = FamilyPlan {
            family: LookSlug::new(family.as_str()).unwrap(),
            family_id: family.clone(),
            head: None,
            kind: PlanKind::Seed,
            members: vec![ScopeMember {
                body: body.clone(),
                realization: realization(&body, "classic_chrome"),
                scope: EvidenceScope::Seed,
                admission: None,
            }],
            nonmembers: Vec::new(),
            missing: Vec::new(),
            cohort_report: None,
        };
        let members = BTreeSet::from([
            CalibrationMember {
                family,
                realization: plan.members[0].realization.clone(),
            },
            CalibrationMember {
                family: LookId::new("provia").unwrap(),
                realization: realization(&body, "provia"),
            },
            CalibrationMember {
                family: LookId::new("provia").unwrap(),
                realization: realization(&peer, "provia"),
            },
        ]);
        let lane = CalibrationLane::Seed;
        let old = release(&mut conn, members.clone(), 1).await;
        assert!(
            model_store::replace_current_calibrations(
                &mut conn,
                lane,
                &BTreeSet::new(),
                &BTreeSet::from([old]),
            )
            .await
            .unwrap()
        );
        assert_eq!(family_pin(&mut conn, &plan).await.unwrap(), Some(old));

        sqlx::query("INSERT INTO audit_log (type, payload, ts) VALUES ('gauge_designation', ?, 5)")
            .bind(
                serde_json::json!({
                    "event": "gauge_designation",
                    "actor": "cli",
                    "body": peer,
                    "exposure_mode": "dr100",
                    "wb_mode": "Custom",
                    "reason": "Designate the component's reference",
                })
                .to_string(),
            )
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(family_pin(&mut conn, &plan).await.unwrap(), None);

        let new = release(&mut conn, members, 2).await;
        assert!(
            model_store::replace_current_calibrations(
                &mut conn,
                lane,
                &BTreeSet::from([old]),
                &BTreeSet::from([new]),
            )
            .await
            .unwrap()
        );
        assert_eq!(family_pin(&mut conn, &plan).await.unwrap(), Some(new));
        for families in [
            vec!["classic-chrome"],
            vec!["classic-chrome", "provia"],
            vec!["provia"],
        ] {
            sqlx::query(
                "INSERT INTO audit_log (type, payload, ts) VALUES ('gauge_designation', ?, 6)",
            )
            .bind(
                serde_json::json!({
                    "event": "gauge_designation",
                    "actor": "cli",
                    "body": peer,
                    "exposure_mode": "dr100",
                    "wb_mode": "Custom",
                    "families": families,
                    "reason": "Change family scope",
                })
                .to_string(),
            )
            .execute(&mut *conn)
            .await
            .unwrap();
            assert_eq!(family_pin(&mut conn, &plan).await.unwrap(), Some(new));
        }
        sqlx::query("INSERT INTO audit_log (type, payload, ts) VALUES ('gauge_designation', ?, 7)")
            .bind(
                serde_json::json!({
                    "event": "gauge_designation",
                    "actor": "cli",
                    "body": peer,
                    "exposure_mode": "dr100",
                    "wb_mode": "Daylight",
                    "reason": "Change reference",
                })
                .to_string(),
            )
            .execute(&mut *conn)
            .await
            .unwrap();
        assert_eq!(family_pin(&mut conn, &plan).await.unwrap(), None);
    }

    #[tokio::test]
    async fn calibration_fingerprint_depends_on_reference_not_designation() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("gauge-fingerprint.sqlite"))
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        for (wb_mode, families) in [
            ("Custom", vec!["classic-chrome"]),
            ("Custom", vec!["classic-chrome", "provia"]),
            ("Daylight", vec!["classic-chrome", "provia"]),
        ] {
            sqlx::query(
                "INSERT INTO audit_log (type, payload, ts) VALUES ('gauge_designation', ?, 5)",
            )
            .bind(
                serde_json::json!({
                    "event": "gauge_designation",
                    "actor": "cli",
                    "body": "fujifilm/x-t4",
                    "exposure_mode": "dr100",
                    "wb_mode": wb_mode,
                    "families": families,
                    "reason": "Designate reference",
                })
                .to_string(),
            )
            .execute(&mut *conn)
            .await
            .unwrap();
        }
        let designations = admin::gauge_designations(&mut conn).await.unwrap();
        let input = CalibrationFingerprint {
            scope: Sha256Hex::from_bytes([1; 32]),
            native: looklab_fit::hierarchical::NativeStageDigest([2; 32]),
            modes: &BTreeMap::new(),
            contributors: &BTreeMap::new(),
            governed: Vec::new(),
            schemas: BTreeMap::new(),
            body_evidence: &BTreeMap::new(),
        };
        let initial = input.digest(Some(&designations[0])).unwrap();
        assert_eq!(initial, input.digest(Some(&designations[1])).unwrap());
        assert_ne!(initial, input.digest(Some(&designations[2])).unwrap());
    }

    #[tokio::test]
    async fn calibration_requests_a_second_native_family_until_the_next_release() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("calibration-evidence.sqlite"))
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let xm1 = UploadBodyId::new("fujifilm/x-m1").unwrap();
        let xt5 = UploadBodyId::new("fujifilm/x-t5").unwrap();
        let member = |body: &UploadBodyId, family: &str| CalibrationMember {
            family: LookId::new(family).unwrap(),
            realization: BodyRealizationId {
                body: body.clone(),
                epoch: ControlEpochId::new(1),
                native_sim: looklab_schema::SimKey::new(family).unwrap(),
            },
        };
        let members = BTreeSet::from([
            member(&xm1, "provia"),
            member(&xm1, "velvia"),
            member(&xt5, "provia"),
            member(&xt5, "velvia"),
        ]);
        let mut evidence = BTreeMap::from([
            (
                xm1.clone(),
                model_store::CalibrationBodyEvidence {
                    families: BTreeSet::from([LookId::new("provia").unwrap()]),
                    alternative_sims: BTreeSet::from([
                        looklab_schema::SimKey::new("velvia").unwrap(),
                        looklab_schema::SimKey::new("astia").unwrap(),
                    ]),
                },
            ),
            (
                xt5.clone(),
                model_store::CalibrationBodyEvidence {
                    families: BTreeSet::from([
                        LookId::new("provia").unwrap(),
                        LookId::new("velvia").unwrap(),
                    ]),
                    alternative_sims: BTreeSet::new(),
                },
            ),
        ]);
        let lane = CalibrationLane::Seed;
        let first = release_with_evidence(
            &mut conn,
            lane,
            members.clone(),
            1,
            Sha256Hex::from_bytes([1; 32]),
            &[],
            &evidence,
        )
        .await;
        assert!(
            model_store::replace_current_calibrations(
                &mut conn,
                lane,
                &BTreeSet::new(),
                &BTreeSet::from([first]),
            )
            .await
            .unwrap()
        );
        crate::bounties::sync_calibration_requests(&mut conn, [first], 1)
            .await
            .unwrap();
        let version = model_store::calibration_version(&mut conn, first)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(version.body_evidence[&xm1].family_count(), 1);
        assert_eq!(
            version.body_evidence[&xm1].limitation(),
            Some(looklab_schema::Limitation::CalibrationNotSeparable)
        );
        assert_eq!(version.body_evidence[&xt5].family_count(), 2);
        assert_eq!(version.body_evidence[&xt5].limitation(), None);
        let requests = model_store::evidence_requests(&mut conn).await.unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(
            request.subject,
            ModelSubject::BodyRealization {
                realization: member(&xm1, "provia").realization
            }
        );
        assert_eq!(
            request.request.kind,
            looklab_schema::EvidenceRequestKind::MissingCalibrationSource
        );
        for word in ["fujifilm/x-m1", "provia", "velvia", "astia"] {
            assert!(request.request.detail.contains(word));
        }
        evidence
            .get_mut(&xm1)
            .unwrap()
            .families
            .insert(LookId::new("velvia").unwrap());
        evidence
            .get_mut(&xm1)
            .unwrap()
            .alternative_sims
            .remove(&looklab_schema::SimKey::new("velvia").unwrap());
        let second = release_with_evidence(
            &mut conn,
            lane,
            members,
            2,
            Sha256Hex::from_bytes([2; 32]),
            &[],
            &evidence,
        )
        .await;
        assert!(
            model_store::replace_current_calibrations(
                &mut conn,
                lane,
                &BTreeSet::from([first]),
                &BTreeSet::from([second]),
            )
            .await
            .unwrap()
        );
        crate::bounties::sync_calibration_requests(&mut conn, [first, second], 2)
            .await
            .unwrap();
        let version = model_store::calibration_version(&mut conn, second)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(version.body_evidence[&xm1].family_count(), 2);
        assert_eq!(version.body_evidence[&xm1].limitation(), None);
        assert!(
            model_store::evidence_requests(&mut conn)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn calibration_version_round_trips_capture_nuisances() {
        use looklab_fit::{
            CalibrationCoordinate, CalibrationJointCovariance, CaptureAxis, CaptureId,
            CaptureNuisance, WbAxis,
        };
        let dir = tempfile::tempdir().unwrap();
        let config = WorkerConfig::new(dir.path().join("db.sqlite"), dir.path().join("blobs"));
        let pool = looklab_server::open_database(&config.db).await.unwrap();
        let body = UploadBodyId::new("fujifilm/x-t5").unwrap();
        let member = CalibrationMember {
            family: LookId::new("provia").unwrap(),
            realization: BodyRealizationId {
                body: body.clone(),
                epoch: ControlEpochId::new(1),
                native_sim: looklab_schema::SimKey::new("provia").unwrap(),
            },
        };
        let covariance = [[0.2, 0.01, -0.02], [0.01, 0.1, 0.003], [-0.02, 0.003, 0.15]];
        let captures = vec![
            CaptureNuisance {
                id: CaptureId::Rerender {
                    credential: [2; 16],
                    group: [3; 16],
                },
                exposure: 0.3,
                wb_log_r: -0.2,
                wb_log_b: 0.1,
                covariance,
            },
            CaptureNuisance {
                id: CaptureId::Image([1; 16]),
                exposure: -0.4,
                wb_log_r: 0.1,
                wb_log_b: 0.2,
                covariance,
            },
        ];
        let joint_covariance = CalibrationJointCovariance::new(
            vec![
                CalibrationCoordinate::Capture(captures[0].id, CaptureAxis::Exposure),
                CalibrationCoordinate::Capture(
                    captures[1].id,
                    CaptureAxis::WhiteBalance(WbAxis::Red),
                ),
            ],
            vec![0.2, 0.03, 0.1],
        )
        .unwrap();
        let stored = StoredCalibration {
            pin: CalibrationPin {
                bodies: Vec::new(),
                gauge: ComponentGauge {
                    designated: looklab_body::BodyId::new(body.as_str()).unwrap(),
                    exposure_mode: ExposureModeId(0),
                    wb_mode: WbModeClass(0),
                    anchored_delta: false,
                },
                log_sigma: BTreeMap::new(),
                joint_covariance: Some(joint_covariance.clone()),
            },
            modes: BTreeMap::from([(
                body.clone(),
                BodyModes {
                    exposure: BTreeMap::from([(
                        ExposureModeId(0),
                        ExposureModeKey::new("dr100").unwrap(),
                    )]),
                    wb: BTreeMap::from([(WbModeClass(0), WbModeKey::new("Daylight").unwrap())]),
                },
            )]),
            sigma: BTreeMap::new(),
            aliases: BTreeMap::new(),
            captures: captures.clone(),
            origin_sets: Vec::new(),
            firmware_references: Vec::new(),
            capture_gauges: vec![
                looklab_fit::CaptureGauge::Exposure {
                    body: body.clone(),
                    mode: ExposureModeId(0),
                },
                looklab_fit::CaptureGauge::Wb {
                    body: body.clone(),
                    mode: WbModeClass(0),
                },
            ],
            chart_illuminants: Vec::new(),
        };
        let hash = store_binding(
            &config,
            &serde_json::to_vec(&stored).unwrap(),
            ArtifactRole::PinnedFitInputs,
        )
        .unwrap()
        .sha256;
        let ids: Vec<_> = captures.iter().map(|capture| capture.id).collect();
        let mut conn = pool.acquire().await.unwrap();
        let id = release_with_payload(
            &mut conn,
            CalibrationLane::Seed,
            BTreeSet::from([member]),
            1,
            hash,
            &ids,
        )
        .await;
        let (release, restored) = load(&mut conn, &config, id).await.unwrap().unwrap();
        assert_eq!(restored.capture_gauges, stored.capture_gauges);
        assert_eq!(release.capture_ids, ids);
        assert_eq!(restored.captures, captures);
        assert_eq!(restored.pin.joint_covariance, Some(joint_covariance));
        drop(conn);
        let modes = BTreeMap::from([(
            body.clone(),
            BodyModes {
                exposure: BTreeMap::from([
                    (ExposureModeId(0), ExposureModeKey::new("dr200").unwrap()),
                    (ExposureModeId(8), ExposureModeKey::new("dr100").unwrap()),
                ]),
                wb: BTreeMap::from([(WbModeClass(9), WbModeKey::new("Daylight").unwrap())]),
            },
        )]);
        assert_eq!(
            prior_capture_gauges(&pool, &config, &BTreeSet::from([id]), &modes)
                .await
                .unwrap(),
            vec![
                looklab_fit::CaptureGauge::Exposure {
                    body: body.clone(),
                    mode: ExposureModeId(8)
                },
                looklab_fit::CaptureGauge::Wb {
                    body,
                    mode: WbModeClass(9)
                },
            ]
        );
    }

    #[tokio::test]
    async fn firmware_reanchor_queues_family_update_and_releases_conditional_fit() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("firmware.sqlite"))
            .await
            .unwrap();
        let data = looklab_fit::synth::multi_body(&looklab_fit::synth::MultiBodyConfig {
            bodies: 1,
            images_per_body: 1,
            samples_per_image: 20,
            look_families: 1,
            exposure_modes: 1,
            wb_modes: 1,
            noise_ucs: 0.15,
            ..Default::default()
        });
        let mut input = data.body_data();
        let subject = input.bodies[0].realizations[0].id.clone();
        let mut target = input.families[0].target.clone();
        let plan = FamilyPlan {
            family: LookSlug::new(target.family.as_str()).unwrap(),
            family_id: target.family.clone(),
            head: None,
            kind: PlanKind::Seed,
            members: vec![ScopeMember {
                body: subject.body.clone(),
                realization: subject.clone(),
                scope: EvidenceScope::Experimental,
                admission: None,
            }],
            nonmembers: Vec::new(),
            missing: Vec::new(),
            cohort_report: None,
        };
        let old = FirmwareId::new(subject.body.clone(), subject.epoch, "1.00").unwrap();
        let new = FirmwareId::new(subject.body.clone(), subject.epoch, "2.00").unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let calibration = release(
            &mut conn,
            BTreeSet::from([CalibrationMember {
                family: plan.family_id.clone(),
                realization: subject.clone(),
            }]),
            1,
        )
        .await;
        model_store::replace_current_calibrations(
            &mut conn,
            CalibrationLane::Seed,
            &BTreeSet::new(),
            &BTreeSet::from([calibration]),
        )
        .await
        .unwrap();
        drop(conn);
        let mut tx = model_store::begin_immediate(&pool).await.unwrap();
        bind_firmware_reference_and_queue(
            &mut tx,
            &plan,
            &subject,
            &BTreeMap::from([(old.version.clone(), 3), (new.version.clone(), 1)]),
            1,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let mut tx = model_store::begin_immediate(&pool).await.unwrap();
        assert_eq!(
            bind_firmware_reference_and_queue(
                &mut tx,
                &plan,
                &subject,
                &BTreeMap::from([(new.version.clone(), 2)]),
                2
            )
            .await
            .unwrap(),
            Some(new.version.clone())
        );
        tx.commit().await.unwrap();
        let family_job = crate::jobs::claim(&pool, 60, 2, crate::jobs::Lane::Fit)
            .await
            .unwrap()
            .unwrap();
        let JobPayload::FamilyUpdate(request) = family_job.payload().unwrap() else {
            panic!("family update");
        };
        assert_eq!(request.family, plan.family_id);
        assert_eq!(request.calibration, calibration);
        let mut pins = PinnedFitInputs {
            log_sigma: BTreeMap::new(),
            aliases: BTreeMap::new(),
            lambdas: StageLambdas::default(),
            firmware: Vec::new(),
            firmware_references: vec![(subject.clone(), old)],
            firmware_arms: Vec::new(),
        };
        assert!(!pins.firmware_reference_matches(&subject, Some(&new)));
        target.version = TargetVersion::new(2).unwrap();
        pins.firmware_references = vec![(subject.clone(), new.clone())];
        let mut tx = model_store::begin_immediate(&pool).await.unwrap();
        fan_out_family(&mut tx, &plan, &target, 3).await.unwrap();
        tx.commit().await.unwrap();
        crate::jobs::complete(&pool, &family_job.id, family_job.attempts)
            .await
            .unwrap();
        let conditional = crate::jobs::claim(&pool, 60, 3, crate::jobs::Lane::Fit)
            .await
            .unwrap()
            .unwrap();
        let JobPayload::RealizationFit(request) = conditional.payload().unwrap() else {
            panic!("conditional fit");
        };
        assert_eq!(request.target, target);
        assert_eq!(request.subject, SubjectKey::for_realization(&subject));
        assert_eq!(request.phase, RealizationPhase::Native);
        assert!(pins.firmware_reference_matches(&subject, Some(&new)));
        input.families = vec![FamilyData::pinned(target.clone(), data.truths[0].1.clone())];
        let realization = &mut input.bodies[0].realizations[0];
        realization.target = target;
        realization.images[0].firmware = new.clone();
        let options = HierOptions {
            pinned_lambdas: BTreeMap::from([(realization.target.clone(), pins.lambdas)]),
            body_pin: BodyPin::Published(vec![BodyResume {
                id: subject.body.clone(),
                state: BodyWarmStart {
                    delta: data.bodies[0].truth_delta,
                    exposure: Vec::new(),
                    wb: Vec::new(),
                },
            }]),
            firmware_references: BTreeMap::from([(subject.clone(), new.clone())]),
            ..Default::default()
        };
        let fit = fit_realizations(&input, &options).unwrap();
        assert_eq!(fit.realizations[0].firmware_reference, Some(new.clone()));
        assert_eq!(
            fit.state.firmware,
            vec![(
                FamilyFirmwareId {
                    family: plan.family_id,
                    realization: subject,
                    firmware: new
                },
                [0.0; 2]
            )]
        );
    }

    #[tokio::test]
    async fn calibration_capture_pin_arrival_queues_every_member_and_keeps_other_lanes_free() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("capture-routing.sqlite"))
            .await
            .unwrap();
        let body = UploadBodyId::new("fujifilm/x-t5").unwrap();
        let plans = [
            ("provia", PlanKind::Seed),
            ("classic-chrome", PlanKind::Seed),
            ("velvia", PlanKind::Qualified),
        ]
        .map(|(film, kind)| FamilyPlan {
            family: LookSlug::new(film).unwrap(),
            family_id: LookId::new(film).unwrap(),
            head: None,
            kind,
            members: vec![ScopeMember {
                body: body.clone(),
                realization: BodyRealizationId {
                    body: body.clone(),
                    epoch: ControlEpochId::new(1),
                    native_sim: looklab_schema::SimKey::new(film).unwrap(),
                },
                scope: EvidenceScope::Experimental,
                admission: None,
            }],
            nonmembers: Vec::new(),
            missing: Vec::new(),
            cohort_report: None,
        });
        let mut conn = pool.acquire().await.unwrap();
        let scopes = scopes(&mut conn, &plans)
            .await
            .unwrap()
            .into_iter()
            .map(|scope| (scope.key().unwrap(), scope))
            .collect::<BTreeMap<_, _>>();
        let (key, seed) = scopes
            .iter()
            .find(|(_, scope)| scope.lane == CalibrationLane::Seed)
            .unwrap();
        let qualified = scopes
            .values()
            .find(|scope| scope.lane == CalibrationLane::Qualified)
            .unwrap();
        let old = release(&mut conn, seed.members(), 1).await;
        let other = release_with_payload(
            &mut conn,
            CalibrationLane::Qualified,
            qualified.members(),
            2,
            Sha256Hex::from_bytes([2; 32]),
            &[],
        )
        .await;
        for (lane, id) in [
            (CalibrationLane::Seed, old),
            (CalibrationLane::Qualified, other),
        ] {
            model_store::replace_current_calibrations(
                &mut conn,
                lane,
                &BTreeSet::new(),
                &BTreeSet::from([id]),
            )
            .await
            .unwrap();
        }
        let shared = looklab_schema::CaptureId::Rerender {
            credential: [1; 16],
            group: [2; 16],
        };
        let new = release_with_payload(
            &mut conn,
            CalibrationLane::Seed,
            seed.members(),
            3,
            Sha256Hex::from_bytes([3; 32]),
            &[shared],
        )
        .await;
        let mut tx = model_store::begin_immediate(&pool).await.unwrap();
        sqlx::query("INSERT INTO model_calibration_schedule (scope, next_due, ready_calibration_id) VALUES (?, 100, ?)")
            .bind(key.to_hex()).bind(new.to_hex()).execute(&mut *tx).await.unwrap();
        publish_ready_calibrations(&mut tx, *key, &scopes, 0)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let payloads: Vec<String> =
            sqlx::query_scalar("SELECT payload FROM jobs WHERE kind = 'family_update'")
                .fetch_all(&mut *conn)
                .await
                .unwrap();
        let routed: BTreeSet<_> = payloads
            .iter()
            .map(|payload| {
                let JobPayload::FamilyUpdate(job) =
                    JobPayload::decode(&JobKind::FamilyUpdate, payload).unwrap()
                else {
                    panic!("family job")
                };
                assert_eq!(job.calibration, new);
                job.family
            })
            .collect();
        assert_eq!(
            routed,
            BTreeSet::from([plans[0].family_id.clone(), plans[1].family_id.clone()])
        );
        assert_eq!(family_pin(&mut conn, &plans[0]).await.unwrap(), Some(new));
        assert_eq!(family_pin(&mut conn, &plans[1]).await.unwrap(), Some(new));
        assert_eq!(family_pin(&mut conn, &plans[2]).await.unwrap(), Some(other));
        assert_eq!(
            model_store::calibration_version(&mut conn, new)
                .await
                .unwrap()
                .unwrap()
                .capture_ids,
            vec![shared]
        );
        assert!(
            model_store::calibration_version(&mut conn, other)
                .await
                .unwrap()
                .unwrap()
                .capture_ids
                .is_empty()
        );
    }

    #[tokio::test]
    async fn calibration_split_activates_both_certified_successors_together() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("split.sqlite"))
            .await
            .unwrap();
        let plans = [
            ("fujifilm/x-t5", "provia"),
            ("fujifilm/x-t4", "classic-chrome"),
        ]
        .map(|(body, film)| {
            let body = UploadBodyId::new(body).unwrap();
            let realization = BodyRealizationId {
                body: body.clone(),
                epoch: ControlEpochId::new(1),
                native_sim: looklab_schema::SimKey::new(film).unwrap(),
            };
            FamilyPlan {
                family: LookSlug::new(film).unwrap(),
                family_id: LookId::new(film).unwrap(),
                head: None,
                kind: PlanKind::Seed,
                members: vec![ScopeMember {
                    body,
                    realization,
                    scope: EvidenceScope::Experimental,
                    admission: None,
                }],
                nonmembers: Vec::new(),
                missing: Vec::new(),
                cohort_report: None,
            }
        });
        let mut conn = pool.acquire().await.unwrap();
        let scopes = scopes(&mut conn, &plans)
            .await
            .unwrap()
            .into_iter()
            .map(|scope| (scope.key().unwrap(), scope))
            .collect::<BTreeMap<_, _>>();
        let old = release(
            &mut conn,
            scopes
                .values()
                .flat_map(CalibrationScope::members)
                .collect(),
            1,
        )
        .await;
        model_store::replace_current_calibrations(
            &mut conn,
            CalibrationLane::Seed,
            &BTreeSet::new(),
            &BTreeSet::from([old]),
        )
        .await
        .unwrap();
        let mut next = BTreeMap::new();
        for (index, (key, scope)) in scopes.iter().enumerate() {
            let id = release(&mut conn, scope.members(), 2 + index as u8).await;
            let mut tx = model_store::begin_immediate(&pool).await.unwrap();
            sqlx::query("INSERT INTO model_calibration_schedule (scope, next_due, ready_calibration_id) VALUES (?, 100, ?)")
                .bind(key.to_hex()).bind(id.to_hex()).execute(&mut *tx).await.unwrap();
            publish_ready_calibrations(&mut tx, *key, &scopes, 0)
                .await
                .unwrap();
            tx.commit().await.unwrap();
            for body in scope.bodies() {
                next.insert(body, id);
            }
            for plan in &plans {
                let body = &plan.members[0].body;
                let active =
                    model_store::current_calibration(&mut conn, body, CalibrationLane::Seed)
                        .await
                        .unwrap();
                assert_eq!(active, Some(if index == 0 { old } else { next[body] }));
            }
            let jobs: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = 'family_update'")
                    .fetch_one(&mut *conn)
                    .await
                    .unwrap();
            assert_eq!(jobs, 2 * index as i64);
        }
    }
}
