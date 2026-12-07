// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_publish::InputTransformVersion;
use looklab_schema::{
    CalibrationLane, CalibrationVersionId, CaptureId, Limitation, ProfileId,
    PublishedSchemaSnapshot, SimKey,
};
use sqlx::Acquire;

use super::*;
use crate::admin::GaugeDesignationId;

const CALIBRATION_OWNER: &str = "calibration_version";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CalibrationMember {
    pub family: LookId,
    pub realization: BodyRealizationId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CalibrationComponentId(pub Sha256Hex);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CalibrationInputDigest(pub Sha256Hex);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CalibrationPayloadHash(pub Sha256Hex);

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(transparent)]
pub struct StationarityUpperNats(f64);

impl StationarityUpperNats {
    pub fn new(nats: f64) -> Result<Self> {
        if !(0.0..=0.001).contains(&nats) {
            return Err(StoreError::InvalidInput(
                "calibration did not meet the stationarity bound".to_owned(),
            ));
        }
        Ok(Self(nats + 0.0))
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CalibrationProvenance {
    pub sources: NumericalSources,
    pub effective_options: Sha256Hex,
    pub stationarity_upper: StationarityUpperNats,
    pub gauge_designation: Option<GaugeDesignationId>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CalibrationBodyPins {
    pub input_transform_version: InputTransformVersion,
    pub schema: PublishedSchemaSnapshot,
    pub artifacts: BodyStatePins,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationBodyEvidence {
    pub families: BTreeSet<LookId>,
    pub alternative_sims: BTreeSet<SimKey>,
}

impl CalibrationBodyEvidence {
    pub fn family_count(&self) -> usize {
        self.families.len()
    }

    pub fn limitation(&self) -> Option<Limitation> {
        (self.family_count() == 1).then_some(Limitation::CalibrationNotSeparable)
    }
}

pub struct NewCalibrationVersion<'a> {
    pub lane: CalibrationLane,
    pub members: &'a BTreeSet<CalibrationMember>,
    pub bodies: &'a BTreeMap<BodyId, CalibrationBodyPins>,
    pub body_evidence: &'a BTreeMap<BodyId, CalibrationBodyEvidence>,
    /// Digest of the ordered native/anchor rows, weights, trust, and physical inventories.
    pub input_digest: CalibrationInputDigest,
    /// Private artifact containing the native physics, covariance, gauge frame and fitted σ.
    pub payload: CalibrationPayloadHash,
    pub capture_ids: &'a [CaptureId],
    pub provenance: &'a CalibrationProvenance,
    pub evidence: &'a EvidenceMembership,
    pub dependencies: &'a [DependencyRef],
}

#[derive(Debug, Clone, PartialEq)]
pub struct CalibrationVersion {
    pub id: CalibrationVersionId,
    pub lane: CalibrationLane,
    pub component_digest: CalibrationComponentId,
    pub input_digest: CalibrationInputDigest,
    pub payload: CalibrationPayloadHash,
    pub capture_ids: Vec<CaptureId>,
    pub provenance: CalibrationProvenance,
    pub evidence: EvidenceMembership,
    pub body_evidence: BTreeMap<BodyId, CalibrationBodyEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalibrationPinHealth {
    Current,
    RetainedEvidence,
    Unusable,
}

fn parse_sha256(text: &str) -> Result<Sha256Hex> {
    Sha256Hex::parse(text).map_err(|error| StoreError::InvalidInput(error.to_string()))
}

pub(super) fn parse_calibration_id(text: &str) -> Result<CalibrationVersionId> {
    CalibrationVersionId::parse(text).map_err(|error| StoreError::InvalidInput(error.to_string()))
}

pub fn calibration_dependency(id: CalibrationVersionId) -> DependencyRef {
    DependencyRef::required(
        DependencyKind::CalibrationVersion,
        DependencyTarget::calibration_version(id),
    )
}

pub fn capture_group_dependency(group: &EvidenceGroupId) -> Result<DependencyRef> {
    Ok(DependencyRef::required(
        DependencyKind::CaptureGroup,
        DependencyTarget::new(group.as_str())?,
    ))
}

pub fn calibration_input_dependencies(
    write: &NewCalibrationVersion<'_>,
) -> Result<BTreeSet<DependencyRef>> {
    let mut dependencies: BTreeSet<_> = write.dependencies.iter().cloned().collect();
    dependencies.extend(write.provenance.sources.dependencies());
    dependencies.insert(DependencyRef::required(
        DependencyKind::EffectiveOptions,
        DependencyTarget::effective_options(write.provenance.effective_options),
    ));
    if let Some(audit) = write.provenance.gauge_designation {
        dependencies.insert(DependencyRef::required(
            DependencyKind::GaugeDesignation,
            DependencyTarget::new(audit.to_string())?,
        ));
    }
    for (body, pins) in write.bodies {
        if pins.schema.body != *body {
            return Err(StoreError::SchemaBodyMismatch {
                schema: pins.schema.body.clone(),
                body: body.clone(),
            });
        }
        let transform_version = pins.input_transform_version.get();
        dependencies.insert(DependencyRef::required(
            DependencyKind::Transform,
            DependencyTarget::transform(body, transform_version),
        ));
        dependencies.insert(DependencyRef::required(
            DependencyKind::Schema,
            DependencyTarget::published_schema(&pins.schema),
        ));
        if let Some(profile) = pins.artifacts.profile {
            dependencies.insert(DependencyRef::required(
                DependencyKind::Profile,
                DependencyTarget::profile(
                    &ProfileId::new(profile.sha256.to_hex())?,
                    transform_version,
                ),
            ));
        }
    }
    for blob in write
        .evidence
        .blobs
        .iter()
        .filter(|blob| blob.role == EvidenceRole::Training)
    {
        dependencies.insert(DependencyRef::required(
            DependencyKind::Image,
            DependencyTarget::image(&blob.image),
        ));
    }
    for role in write
        .evidence
        .roles
        .iter()
        .filter(|role| role.role == EvidenceRole::Training)
    {
        dependencies.insert(DependencyRef::required(
            DependencyKind::Contribution,
            DependencyTarget::contribution(&role.contribution),
        ));
    }
    for group in write
        .evidence
        .groups
        .iter()
        .filter(|group| group.role == EvidenceRole::Training)
    {
        dependencies.insert(capture_group_dependency(&group.group)?);
    }
    for capture in write.capture_ids {
        match *capture {
            CaptureId::Rerender { group, .. } => {
                let group = EvidenceGroupId::new(format!(
                    "rerender-{}",
                    uuid::Uuid::from_bytes(group).simple()
                ))?;
                dependencies.insert(capture_group_dependency(&group)?);
            }
            CaptureId::Image(image) => {
                let image = ImageRef::new(uuid::Uuid::from_bytes(image).to_string())?;
                dependencies.insert(DependencyRef::required(
                    DependencyKind::Image,
                    DependencyTarget::image(&image),
                ));
                dependencies.insert(capture_group_dependency(&EvidenceGroupId::new(
                    image.as_str(),
                )?)?);
            }
        }
    }
    let required: BTreeSet<_> = dependencies
        .iter()
        .filter(|edge| edge.required)
        .map(|edge| (edge.kind, edge.target.clone()))
        .collect();
    dependencies
        .retain(|edge| edge.required || !required.contains(&(edge.kind, edge.target.clone())));
    Ok(dependencies)
}

fn canonical_evidence(evidence: &EvidenceMembership) -> EvidenceMembership {
    let mut evidence = evidence.clone();
    evidence.blobs.sort_unstable_by(|left, right| {
        (&left.image, left.samples_hash, left.role).cmp(&(
            &right.image,
            right.samples_hash,
            right.role,
        ))
    });
    evidence.blobs.dedup();
    evidence
        .groups
        .sort_unstable_by(|left, right| (&left.group, left.role).cmp(&(&right.group, right.role)));
    evidence.groups.dedup();
    evidence.roles.sort_unstable_by(|left, right| {
        (&left.contribution, left.role).cmp(&(&right.contribution, right.role))
    });
    evidence.roles.dedup();
    evidence.evaluated_images.sort_unstable();
    evidence.evaluated_images.dedup();
    evidence.evaluated_contributions.sort_unstable();
    evidence.evaluated_contributions.dedup();
    evidence
}

fn calibration_hash(domain: &[u8], content: &impl Serialize) -> Result<[u8; 32]> {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    serde_json::to_writer(&mut hasher, content)?;
    Ok(hasher.finalize().into())
}

fn calibration_component(
    lane: CalibrationLane,
    members: &BTreeSet<CalibrationMember>,
) -> Result<CalibrationComponentId> {
    Ok(CalibrationComponentId(Sha256Hex::from_bytes(
        calibration_hash(b"looklab/calibration-component/v1\0", &(lane, members))?,
    )))
}

pub async fn latest_certified_calibration(
    conn: &mut SqliteConnection,
    lane: CalibrationLane,
    members: &BTreeSet<CalibrationMember>,
) -> Result<Option<CalibrationVersionId>> {
    let component = calibration_component(lane, members)?;
    let version: Option<String> = sqlx::query_scalar(
        "SELECT id FROM model_calibration_versions WHERE component_digest = ?
         ORDER BY created_at DESC, rowid DESC LIMIT 1",
    )
    .bind(component.0.to_hex())
    .fetch_optional(conn)
    .await?;
    version.as_deref().map(parse_calibration_id).transpose()
}

pub async fn create_calibration_version(
    conn: &mut SqliteConnection,
    write: &NewCalibrationVersion<'_>,
    snapshot: &[DependencyGeneration],
    now: i64,
) -> Result<CalibrationVersionId> {
    let scoped_bodies: BTreeSet<_> = write
        .members
        .iter()
        .map(|member| &member.realization.body)
        .collect();
    if scoped_bodies.is_empty() || scoped_bodies.into_iter().ne(write.bodies.keys()) {
        return Err(StoreError::InvalidInput(
            "calibration must materialize each scoped body once".to_owned(),
        ));
    }
    if write.body_evidence.keys().ne(write.bodies.keys())
        || write.body_evidence.iter().any(|(body, evidence)| {
            evidence.families.iter().any(|family| {
                !write
                    .members
                    .iter()
                    .any(|member| &member.realization.body == body && &member.family == family)
            })
        })
    {
        return Err(StoreError::InvalidInput(
            "calibration evidence must match scoped bodies and families".to_owned(),
        ));
    }
    if write
        .evidence
        .blobs
        .iter()
        .any(|blob| blob.role == EvidenceRole::Assessment)
        || write
            .evidence
            .groups
            .iter()
            .any(|group| group.role == EvidenceRole::Assessment)
        || write
            .evidence
            .roles
            .iter()
            .any(|role| role.role == EvidenceRole::Assessment)
    {
        return Err(StoreError::InvalidInput(
            "calibration has no assessment evidence".to_owned(),
        ));
    }
    let evidence = canonical_evidence(write.evidence);
    let mut captures = write.capture_ids.to_vec();
    captures.sort_unstable();
    if captures.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(StoreError::InvalidInput(
            "duplicate calibration capture".to_owned(),
        ));
    }
    let expected = snapshot_map(snapshot);
    let dependencies = calibration_input_dependencies(write)?;
    let edges = dependencies
        .iter()
        .map(|dependency| {
            expected
                .get(&(dependency.kind, dependency.target.clone()))
                .map(|generation| (dependency, *generation))
                .ok_or_else(|| StoreError::UnregisteredDependency {
                    dependency: dependency.clone(),
                })
        })
        .collect::<Result<Vec<_>>>()?;
    let component = calibration_component(write.lane, write.members)?;
    let id = CalibrationVersionId::from_digest(calibration_hash(
        b"looklab/calibration-version/v3\0",
        &(
            component,
            write.input_digest,
            write.payload,
            write.provenance,
            write.bodies,
            write.body_evidence,
            &evidence,
            &edges,
            &captures,
        ),
    )?);
    let mut txn = conn.begin().await?;
    if !sources_current(&mut txn, &write.provenance.sources).await? {
        return Err(StoreError::SupersededSources);
    }
    for (dependency, generation) in &edges {
        if revoked_dependency(&mut txn, dependency).await? {
            return Err(StoreError::RevokedDependency {
                dependency: (*dependency).clone(),
            });
        }
        if dependency_generation(&mut txn, dependency).await? != Some(*generation) {
            return Err(StoreError::StaleDependency {
                dependency: (*dependency).clone(),
            });
        }
    }
    let version_key = id.to_hex();
    if sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM model_calibration_versions WHERE id = ?)",
    )
    .bind(&version_key)
    .fetch_one(&mut *txn)
    .await?
    {
        return Ok(id);
    }
    let edges = dependencies.into_iter().collect::<Vec<_>>();
    insert_dependency_edges(&mut txn, CALIBRATION_OWNER, &version_key, &edges, now).await?;
    let dependency = calibration_dependency(id);
    let body_snapshot = [DependencyGeneration {
        generation: register_dependency(&mut txn, &dependency, now).await?,
        dependency: dependency.clone(),
    }];
    for (body, pins) in write.bodies {
        let stage = BodyStateStage::Published;
        let version = reserve_body_state(&mut txn, body, stage, now).await?;
        insert_body_state(
            &mut txn,
            &BodyStateRecord {
                body: body.clone(),
                version,
                stage,
                pins: pins.artifacts.clone(),
                dependencies: vec![dependency.clone()],
            },
            &body_snapshot,
            now,
        )
        .await?;
        sqlx::query(
                "INSERT INTO model_calibration_body_states
                 (calibration_id, body, body_state_version, input_transform_version) VALUES (?, ?, ?, ?)",
            )
            .bind(&version_key)
            .bind(body.as_str())
            .bind(i64::from(version.get()))
            .bind(i64::from(pins.input_transform_version.get()))
            .execute(&mut *txn)
            .await?;
    }
    for member in write.members {
        sqlx::query(
                "INSERT INTO model_calibration_members (calibration_id, family, body, epoch, native_sim)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&version_key)
            .bind(member.family.as_str())
            .bind(member.realization.body.as_str())
            .bind(i64::from(member.realization.epoch.get()))
            .bind(member.realization.native_sim.as_str())
            .execute(&mut *txn)
            .await?;
    }
    sqlx::query(
        "INSERT INTO model_calibration_versions
         (id, lane, component_digest, input_digest, payload_sha256, fitter, evaluator, model,
          effective_options, stationarity_nats, evidence_membership, gauge_designation, created_at, capture_ids, body_evidence)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&version_key)
    .bind(write.lane.as_str())
    .bind(component.0.to_hex())
    .bind(write.input_digest.0.to_hex())
    .bind(write.payload.0.to_hex())
    .bind(write.provenance.sources.fitter.as_str())
    .bind(write.provenance.sources.evaluator.as_str())
    .bind(write.provenance.sources.model.as_str())
    .bind(write.provenance.effective_options.to_hex())
    .bind(write.provenance.stationarity_upper.get())
    .bind(serde_json::to_string(&evidence)?)
    .bind(
        write
            .provenance
            .gauge_designation
            .map(GaugeDesignationId::get),
    )
    .bind(now)
    .bind(serde_json::to_string(&captures)?)
    .bind(serde_json::to_string(write.body_evidence)?)
    .execute(&mut *txn)
    .await?;
    txn.commit().await?;
    Ok(id)
}

pub async fn calibration_version(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
) -> Result<Option<CalibrationVersion>> {
    let row = sqlx::query("SELECT * FROM model_calibration_versions WHERE id = ?")
        .bind(id.to_hex())
        .fetch_optional(&mut *conn)
        .await?;
    row.map(|row| {
        let gauge_designation = row
            .try_get::<Option<i64>, _>("gauge_designation")?
            .map(|seq| {
                GaugeDesignationId::deserialize(serde::de::value::I64Deserializer::<
                    serde_json::Error,
                >::new(seq))
            })
            .transpose()?;
        Ok(CalibrationVersion {
            id,
            lane: CalibrationLane::parse(row.try_get("lane")?)?,
            component_digest: CalibrationComponentId(parse_sha256(
                row.try_get("component_digest")?,
            )?),
            input_digest: CalibrationInputDigest(parse_sha256(row.try_get("input_digest")?)?),
            payload: CalibrationPayloadHash(parse_sha256(row.try_get("payload_sha256")?)?),
            provenance: CalibrationProvenance {
                sources: NumericalSources {
                    fitter: SourceRef::new(row.try_get::<String, _>("fitter")?)?,
                    evaluator: SourceRef::new(row.try_get::<String, _>("evaluator")?)?,
                    model: SourceRef::new(row.try_get::<String, _>("model")?)?,
                },
                effective_options: parse_sha256(row.try_get("effective_options")?)?,
                stationarity_upper: StationarityUpperNats::new(row.try_get("stationarity_nats")?)?,
                gauge_designation,
            },
            evidence: serde_json::from_str(row.try_get("evidence_membership")?)?,
            capture_ids: serde_json::from_str(row.try_get("capture_ids")?)?,
            body_evidence: serde_json::from_str(row.try_get("body_evidence")?)?,
        })
    })
    .transpose()
}

pub async fn calibration_body_evidence(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
    body: &BodyId,
) -> Result<Option<CalibrationBodyEvidence>> {
    let evidence: Option<String> = sqlx::query_scalar(
        "SELECT e.value FROM model_calibration_versions v, json_each(v.body_evidence) e
         WHERE v.id = ? AND e.key = ?",
    )
    .bind(id.to_hex())
    .bind(body.as_str())
    .fetch_optional(conn)
    .await?;
    evidence
        .map(|value| serde_json::from_str(&value).map_err(StoreError::from))
        .transpose()
}

pub async fn calibration_members(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
) -> Result<BTreeSet<CalibrationMember>> {
    let rows = sqlx::query("SELECT family, body, epoch, native_sim FROM model_calibration_members WHERE calibration_id = ?")
        .bind(id.to_hex()).fetch_all(&mut *conn).await?;
    rows.into_iter()
        .map(|row| {
            Ok(CalibrationMember {
                family: look_id(row.try_get("family")?)?,
                realization: BodyRealizationId {
                    body: body_id(row.try_get("body")?)?,
                    epoch: ControlEpochId::new(
                        u32::try_from(row.try_get::<i64, _>("epoch")?)
                            .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                    ),
                    native_sim: SimKey::new(row.try_get("native_sim")?)
                        .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                },
            })
        })
        .collect()
}

pub async fn calibration_body_state(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
    body: &BodyId,
) -> Result<Option<BodyStateVersion>> {
    let version: Option<i64> = sqlx::query_scalar(
        "SELECT body_state_version FROM model_calibration_body_states WHERE calibration_id = ? AND body = ?",
    ).bind(id.to_hex()).bind(body.as_str()).fetch_optional(&mut *conn).await?;
    Ok(version.and_then(|version| BodyStateVersion::new(u32::try_from(version).ok()?)))
}

pub async fn body_state_calibration(
    conn: &mut SqliteConnection,
    body: &BodyId,
    state: BodyStateVersion,
) -> Result<Option<CalibrationVersionId>> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT calibration_id FROM model_calibration_body_states WHERE body = ? AND body_state_version = ?",
    ).bind(body.as_str()).bind(i64::from(state.get())).fetch_optional(&mut *conn).await?;
    id.as_deref().map(parse_calibration_id).transpose()
}

pub async fn family_calibration_pin(
    conn: &mut SqliteConnection,
    target: &FamilyTargetId,
) -> Result<Option<CalibrationVersionId>> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT calibration_id FROM model_family_calibration_pins WHERE family = ? AND target_version = ?",
    ).bind(target.family.as_str()).bind(i64::from(target.version.get())).fetch_optional(&mut *conn).await?;
    id.as_deref().map(parse_calibration_id).transpose()
}

pub async fn current_calibration_binding(
    conn: &mut SqliteConnection,
    body: &BodyId,
    lane: CalibrationLane,
) -> Result<Option<CalibrationVersionId>> {
    let id: Option<String> = sqlx::query_scalar(
        "SELECT calibration_id FROM model_calibration_current WHERE body = ? AND lane = ?",
    )
    .bind(body.as_str())
    .bind(lane.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    id.as_deref().map(parse_calibration_id).transpose()
}

pub async fn current_calibration(
    conn: &mut SqliteConnection,
    body: &BodyId,
    lane: CalibrationLane,
) -> Result<Option<CalibrationVersionId>> {
    let Some(id) = current_calibration_binding(conn, body, lane).await? else {
        return Ok(None);
    };
    Ok((calibration_pin_health(conn, id).await? != CalibrationPinHealth::Unusable).then_some(id))
}

pub async fn current_family_calibrations(
    conn: &mut SqliteConnection,
    family: &LookId,
    lane: CalibrationLane,
) -> Result<BTreeSet<CalibrationVersionId>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT calibration_id FROM model_family_calibration_current WHERE family = ? AND lane = ?",
    )
    .bind(family.as_str())
    .bind(lane.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut current = BTreeSet::new();
    for key in ids {
        let id = parse_calibration_id(&key)?;
        if calibration_pin_health(conn, id).await? != CalibrationPinHealth::Unusable {
            current.insert(id);
        }
    }
    Ok(current)
}

/// `expected` includes displaced components on splits and merges. Returns true only when bindings change.
pub async fn replace_current_calibrations(
    conn: &mut SqliteConnection,
    lane: CalibrationLane,
    expected: &BTreeSet<CalibrationVersionId>,
    successors: &BTreeSet<CalibrationVersionId>,
) -> Result<bool> {
    if expected == successors {
        return Ok(false);
    }
    let mut txn = conn.begin().await?;
    let mut successor_bodies = BTreeSet::new();
    let mut successor_families = BTreeMap::new();
    for id in expected {
        if !mapped_calibration(&mut txn, lane, *id).await? {
            return Ok(false);
        }
    }
    for id in successors {
        let version_key = id.to_hex();
        if calibration_pin_health(&mut txn, *id).await? != CalibrationPinHealth::Current {
            return Ok(false);
        }
        let version_lane: Option<String> =
            sqlx::query_scalar("SELECT lane FROM model_calibration_versions WHERE id = ?")
                .bind(&version_key)
                .fetch_optional(&mut *txn)
                .await?;
        if version_lane.as_deref() != Some(lane.as_str()) {
            return Ok(false);
        }
        let members = calibration_members(&mut txn, *id).await?;
        let bodies: BTreeSet<_> = members
            .iter()
            .map(|member| &member.realization.body)
            .collect();
        for body in bodies {
            if !successor_bodies.insert(body.clone()) {
                return Ok(false);
            }
        }
        if lane != CalibrationLane::Experimental {
            for member in members {
                if let Some(other) = successor_families.insert(member.family, *id)
                    && other != *id
                {
                    return Ok(false);
                }
            }
        }
        let overlaps: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT c.calibration_id FROM model_calibration_current c
             JOIN model_calibration_body_states b ON b.body = c.body
             WHERE b.calibration_id = ? AND c.lane = ?
             UNION
             SELECT DISTINCT c.calibration_id FROM model_family_calibration_current c
             JOIN model_calibration_members m ON m.family = c.family
             WHERE m.calibration_id = ? AND c.lane = ? AND c.lane <> 'experimental'",
        )
        .bind(&version_key)
        .bind(lane.as_str())
        .bind(&version_key)
        .bind(lane.as_str())
        .fetch_all(&mut *txn)
        .await?;
        for overlap in overlaps {
            if !expected.contains(&parse_calibration_id(&overlap)?) {
                return Ok(false);
            }
        }
    }
    for id in expected {
        sqlx::query("DELETE FROM model_calibration_current WHERE lane = ? AND calibration_id = ?")
            .bind(lane.as_str())
            .bind(id.to_hex())
            .execute(&mut *txn)
            .await?;
    }
    for id in successors {
        sqlx::query(
            "INSERT INTO model_calibration_current (body, lane, calibration_id)
             SELECT body, ?, calibration_id FROM model_calibration_body_states WHERE calibration_id = ?",
        ).bind(lane.as_str()).bind(id.to_hex()).execute(&mut *txn).await?;
    }
    txn.commit().await?;
    Ok(true)
}

async fn mapped_calibration(
    conn: &mut SqliteConnection,
    lane: CalibrationLane,
    id: CalibrationVersionId,
) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM model_calibration_current WHERE lane = ? AND calibration_id = ?)")
        .bind(lane.as_str()).bind(id.to_hex()).fetch_one(&mut *conn).await?)
}

/// Bind before recording a revision in the transaction that publishes the new native target.
/// `false` means the target already has a different pin or the release is no longer current for the family.
pub async fn bind_family_calibration(
    conn: &mut SqliteConnection,
    target: &FamilyTargetId,
    id: CalibrationVersionId,
    now: i64,
) -> Result<bool> {
    let mut txn = conn.begin().await?;
    if let Some(existing) = family_calibration_pin(&mut txn, target).await? {
        return Ok(existing == id);
    }
    if calibration_pin_health(&mut txn, id).await? == CalibrationPinHealth::Unusable {
        return Ok(false);
    }
    let bound = sqlx::query(
        "INSERT INTO model_family_calibration_pins (family, target_version, calibration_id)
         SELECT family, ?, calibration_id FROM model_family_calibration_current
         WHERE family = ? AND calibration_id = ?",
    )
    .bind(i64::from(target.version.get()))
    .bind(target.family.as_str())
    .bind(id.to_hex())
    .execute(&mut *txn)
    .await?
    .rows_affected()
        != 0;
    if bound {
        insert_dependency_edges(
            &mut txn,
            "family_head",
            &target.to_key(),
            &[calibration_dependency(id)],
            now,
        )
        .await?;
    }
    txn.commit().await?;
    Ok(bound)
}

pub async fn calibration_trained_on_group(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
    group: &EvidenceGroupId,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM model_dependencies
         WHERE owner_kind = 'calibration_version' AND owner_id = ?
           AND kind = 'capture_group' AND target = ? AND required = 1)",
    )
    .bind(id.to_hex())
    .bind(group.as_str())
    .fetch_one(&mut *conn)
    .await?)
}

async fn advance_calibration_work(
    conn: &mut SqliteConnection,
    body: &BodyId,
    lane: CalibrationLane,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_calibration_pending (body, lane, generation) VALUES (?, ?, 1)
         ON CONFLICT (body, lane) DO UPDATE SET generation = generation + 1",
    )
    .bind(body.as_str())
    .bind(lane.as_str())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub async fn note_calibration_change(
    conn: &mut SqliteConnection,
    body: &BodyId,
    lane: CalibrationLane,
    now: i64,
) -> Result<()> {
    advance_calibration_work(conn, body, lane).await?;
    crate::model_events::request_refit(conn, now).await?;
    Ok(())
}

pub async fn note_body_calibration_change(
    conn: &mut SqliteConnection,
    body: &BodyId,
    now: i64,
) -> Result<()> {
    request_body_calibration(conn, body, now).await?;
    note_body_realization_change(conn, body, now).await
}

pub(crate) async fn request_body_calibration(
    conn: &mut SqliteConnection,
    body: &BodyId,
    now: i64,
) -> Result<()> {
    let lanes = body_calibration_lanes(conn, body, true).await?;
    if lanes.is_empty() {
        advance_calibration_work(conn, body, CalibrationLane::Seed).await?;
    } else {
        for lane in lanes {
            advance_calibration_work(conn, body, lane).await?;
        }
    }
    crate::model_events::request_refit(conn, now).await?;
    Ok(())
}

pub(super) async fn note_unbound_calibration_change(
    conn: &mut SqliteConnection,
    body: &BodyId,
    now: i64,
) -> Result<()> {
    for lane in body_calibration_lanes(conn, body, false).await? {
        note_calibration_change(conn, body, lane, now).await?;
    }
    Ok(())
}

pub(crate) async fn body_calibration_lanes(
    conn: &mut SqliteConnection,
    body: &BodyId,
    include_bound: bool,
) -> Result<Vec<CalibrationLane>> {
    let lanes: Vec<String> = sqlx::query_scalar(
        "WITH lanes(lane) AS (
             SELECT lane FROM model_calibration_current WHERE body = ?1
             UNION SELECT lane FROM model_calibration_pending WHERE body = ?1
             UNION
             SELECT CASE WHEN r.role = ?2 THEN ?3 ELSE ?4 END
             FROM model_family_cohort m JOIN model_cohort_revisions r
                 ON r.family = m.family AND r.revision = m.cohort_revision
             WHERE m.body = ?1 AND r.revision = (
                 SELECT MAX(new.revision) FROM model_cohort_revisions new WHERE new.family = r.family)
         )
         SELECT lane FROM lanes WHERE ?5 OR NOT EXISTS (
             SELECT 1 FROM model_calibration_current c WHERE c.body = ?1 AND c.lane = lanes.lane
             AND NOT EXISTS (SELECT 1 FROM model_revoked_dependencies d
                             WHERE d.kind = ?6 AND d.target = c.calibration_id))",
    )
    .bind(body.as_str())
    .bind(CohortRole::Admitted.as_str())
    .bind(CalibrationLane::Qualified.as_str())
    .bind(CalibrationLane::Seed.as_str())
    .bind(include_bound)
    .bind(DependencyKind::CalibrationVersion.as_str())
    .fetch_all(conn)
    .await?;
    lanes
        .iter()
        .map(|lane| CalibrationLane::parse(lane).map_err(StoreError::from))
        .collect()
}

pub(super) async fn fence_changed_cohort(
    conn: &mut SqliteConnection,
    family: &LookId,
    now: i64,
) -> Result<BTreeSet<BodyId>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.calibration_id, c.body FROM model_calibration_current c
         JOIN model_family_calibration_current f USING (calibration_id, lane)
         WHERE f.family = ? AND f.lane = ? AND NOT EXISTS (
             SELECT 1 FROM model_revoked_dependencies r
             WHERE r.kind = ? AND r.target = c.calibration_id)",
    )
    .bind(family.as_str())
    .bind(CalibrationLane::Qualified.as_str())
    .bind(DependencyKind::CalibrationVersion.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut calibrations = BTreeSet::new();
    let mut bodies = BTreeSet::new();
    for (id, body) in rows {
        calibrations.insert(parse_calibration_id(&id)?);
        bodies.insert(body_id(&body)?);
    }
    for id in calibrations {
        expedite_calibration(conn, id, now).await?;
        fence_dependency(
            conn,
            DependencyKind::CalibrationVersion,
            &DependencyTarget::calibration_version(id),
            InvalidationReason::CohortReinterpretation,
            now,
        )
        .await?;
    }
    Ok(bodies)
}

pub(super) async fn note_body_realization_change(
    conn: &mut SqliteConnection,
    body: &BodyId,
    now: i64,
) -> Result<()> {
    for subject in body_realization_subjects(conn, body).await? {
        note_evidence_arrival(conn, &SubjectKey::new(subject)?, now).await?;
    }
    Ok(())
}

pub(super) async fn body_realization_subjects(
    conn: &mut SqliteConnection,
    body: &BodyId,
) -> Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT key FROM model_subjects WHERE kind = 'body_realization' AND body = ?",
    )
    .bind(body.as_str())
    .fetch_all(conn)
    .await?)
}

pub(super) async fn record_deferred_calibration_repair(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
    now: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO model_calibration_repairs (calibration_id, first_removed_at, last_removed_at)
         SELECT ?1, ?2, ?2
         WHERE EXISTS (SELECT 1 FROM model_calibration_current WHERE calibration_id = ?1)
         ON CONFLICT (calibration_id) DO UPDATE
         SET last_removed_at = max(excluded.last_removed_at, last_removed_at)",
    )
    .bind(id.to_hex())
    .bind(now)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

pub(super) async fn expedite_calibration(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
    now: i64,
) -> Result<bool> {
    let work = sqlx::query(
        "INSERT INTO model_calibration_pending (body, lane, generation)
         SELECT body, lane, 1 FROM model_calibration_current
         WHERE calibration_id = ?1 AND NOT EXISTS (
             SELECT 1 FROM model_revoked_dependencies
             WHERE kind = 'calibration_version' AND target = ?1)
         ON CONFLICT (body, lane) DO UPDATE SET generation = generation + 1",
    )
    .bind(id.to_hex())
    .execute(&mut *conn)
    .await?;
    if work.rows_affected() > 0 {
        crate::model_events::request_refit(conn, now).await?;
    }
    Ok(work.rows_affected() > 0)
}

pub(super) fn unusable_calibration_input(reason: InvalidationReason) -> bool {
    reason.withdraws()
        || matches!(
            reason,
            InvalidationReason::TransformReinterpretation
                | InvalidationReason::ProfileReinterpretation
                | InvalidationReason::SchemaReinterpretation
                | InvalidationReason::CohortReinterpretation
                | InvalidationReason::GaugeReinterpretation
        )
}

pub async fn calibration_pin_health(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
) -> Result<CalibrationPinHealth> {
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM model_calibration_versions v WHERE v.id = ?
         AND NOT EXISTS (SELECT 1 FROM model_revoked_dependencies r WHERE r.target = v.id AND r.kind = ?))",
    )
    .bind(id.to_hex())
    .bind(DependencyKind::CalibrationVersion.as_str())
    .fetch_one(&mut *conn)
    .await?
    {
        return Ok(CalibrationPinHealth::Unusable);
    }
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT d.kind, g.reason, r.reason FROM model_dependencies d
         JOIN model_dependency_generations g USING (kind, target)
         LEFT JOIN model_revoked_dependencies r USING (kind, target)
         WHERE d.owner_kind = 'calibration_version' AND d.owner_id = ? AND d.required = 1
           AND (g.generation <> d.generation OR r.kind IS NOT NULL)",
    )
    .bind(id.to_hex())
    .fetch_all(&mut *conn)
    .await?;
    let mut health = CalibrationPinHealth::Current;
    for (kind, current, revocation) in rows {
        let kind = DependencyKind::parse(&kind)?;
        let Some(reason) = revocation.or(current) else {
            continue;
        };
        let reason = InvalidationReason::parse(&reason)?;
        if reason == InvalidationReason::IdentityMerge {
            continue;
        }
        if retained_calibration_evidence(kind, reason) {
            health = CalibrationPinHealth::RetainedEvidence;
        } else if unusable_calibration_input(reason) {
            return Ok(CalibrationPinHealth::Unusable);
        }
    }
    Ok(health)
}

pub(super) async fn calibration_allows_new_selection(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
    use_: ProjectionUse,
) -> Result<bool> {
    match calibration_pin_health(conn, id).await? {
        CalibrationPinHealth::Unusable => Ok(false),
        CalibrationPinHealth::RetainedEvidence => Ok(use_ != ProjectionUse::QualifiedMatch),
        CalibrationPinHealth::Current => Ok(true),
    }
}

pub async fn calibration_lane(
    conn: &mut SqliteConnection,
    id: CalibrationVersionId,
) -> Result<Option<CalibrationLane>> {
    let lane: Option<String> =
        sqlx::query_scalar("SELECT lane FROM model_calibration_versions WHERE id = ?")
            .bind(id.to_hex())
            .fetch_optional(conn)
            .await?;
    lane.as_deref()
        .map(CalibrationLane::parse)
        .transpose()
        .map_err(Into::into)
}

pub(super) async fn report_independent_of_calibration(
    conn: &mut SqliteConnection,
    body: &BodyId,
    report: &ModelReportId,
    pins: impl IntoIterator<Item = CalibrationVersionId>,
) -> Result<bool> {
    let mut pins = pins.into_iter().peekable();
    if pins.peek().is_none() {
        return Ok(true);
    }
    let assessed: BTreeSet<_> = report_evidence(conn, report)
        .await?
        .into_iter()
        .flat_map(|evidence| evidence.evaluated_images)
        .collect();
    if assessed.is_empty() {
        return Ok(false);
    }
    let mut trained_images = BTreeSet::new();
    let mut trained_groups = BTreeSet::new();
    for pin in pins {
        let Some(calibration) = calibration_version(conn, pin).await? else {
            return Ok(false);
        };
        trained_images.extend(
            calibration
                .evidence
                .blobs
                .into_iter()
                .filter(|blob| blob.role == EvidenceRole::Training)
                .map(|blob| blob.image),
        );
        trained_groups.extend(
            calibration
                .evidence
                .groups
                .into_iter()
                .filter(|group| group.role == EvidenceRole::Training)
                .map(|group| group.group),
        );
    }
    if !assessed.is_disjoint(&trained_images) {
        return Ok(false);
    }
    let identity = HoldoutIdentity::load(conn).await?;
    let trained = identity.read_images(conn, body, &trained_images).await?;
    let mut trained_units = BTreeSet::new();
    for (unit, group) in trained.into_values() {
        trained_units.insert(unit);
        trained_groups.insert(group);
    }
    let observed = identity.read_images(conn, body, &assessed).await?;
    Ok(observed.len() == assessed.len()
        && observed.values().all(|(unit, group)| {
            unit.is_reserved() && !trained_units.contains(unit) && !trained_groups.contains(group)
        }))
}

pub(super) fn retained_calibration_evidence(
    kind: DependencyKind,
    reason: InvalidationReason,
) -> bool {
    matches!(
        kind,
        DependencyKind::Image | DependencyKind::Contribution | DependencyKind::CaptureGroup
    ) && matches!(
        reason,
        InvalidationReason::Withdrawal
            | InvalidationReason::Exclusion
            | InvalidationReason::EvidenceLoss
            | InvalidationReason::EvidenceEligibilityChanged
    )
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CalibrationConsumers {
    pub targets: BTreeSet<FamilyTargetId>,
    pub realizations: BTreeSet<RealizationRevisionId>,
    pub reports: BTreeSet<ModelReportId>,
    pub bundles: BTreeSet<MatchBundleRevisionId>,
}

/// Includes historical pins even when no body pool or current selection remains.
pub async fn calibration_consumers(
    conn: &mut SqliteConnection,
    dependency: &DependencyRef,
) -> Result<BTreeMap<CalibrationVersionId, CalibrationConsumers>> {
    let mut queue = VecDeque::from([(dependency.kind, dependency.target.clone(), None)]);
    let mut visited = BTreeSet::new();
    let mut releases = BTreeMap::<_, CalibrationConsumers>::new();
    while let Some((kind, target, release)) = queue.pop_front() {
        let release = if kind == DependencyKind::CalibrationVersion {
            let id = parse_calibration_id(target.as_str())?;
            if release.is_some_and(|origin| origin != id) {
                queue.push_back((kind, target.clone(), Some(id)));
            }
            release.or(Some(id))
        } else {
            release
        };
        if !visited.insert((kind, target.clone(), release)) {
            continue;
        }
        if let Some(release) = release {
            let consumers = releases.entry(release).or_default();
            match kind {
                DependencyKind::FamilyVersion => {
                    consumers
                        .targets
                        .insert(FamilyTargetId::parse(target.as_str())?);
                }
                DependencyKind::RealizationRevision => {
                    consumers
                        .realizations
                        .insert(RealizationRevisionId::new(target.as_str())?);
                }
                DependencyKind::Report => {
                    consumers.reports.insert(report_id(target.as_str())?);
                }
                DependencyKind::BundleRevision => {
                    consumers.bundles.insert(
                        MatchBundleRevisionId::parse(target.as_str())
                            .map_err(|error| StoreError::InvalidInput(error.to_string()))?,
                    );
                }
                _ => {}
            }
        }
        for (owner, id) in dependent_owners(conn, kind, &target).await? {
            if let Some((next, target)) = owner.edge(conn, id).await? {
                queue.push_back((next, target, release));
            }
        }
    }
    Ok(releases)
}
