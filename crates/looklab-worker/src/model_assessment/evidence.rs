// SPDX-License-Identifier: AGPL-3.0-or-later
//! Candidate evidence selection and the shared held-out group partition.

use std::collections::{BTreeMap, BTreeSet};

use looklab_model::realization::Settings;
use looklab_schema::{
    AssessedPoint, BodyRealizationVersionId, CellId, DependencyGeneration, DependencyKind,
    DependencyRef, DependencyTarget, IdentityResolutionRef, ImageRef, SettingCombination,
    SettingValue,
};
use looklab_server::model_store::{
    self, EvidenceBlob, EvidenceGroupId, EvidenceMembership, EvidenceRole,
};
use sqlx::SqlitePool;

use crate::config::WorkerConfig;
use crate::error::{Result, WorkerError};
use crate::pool::{
    self, EvidenceScope, HoldoutIdentity, HoldoutUnit, LookPool, PhysicalContext, PoolImage,
};

pub(crate) struct EvidenceImage {
    pub pool_index: usize,
    pub group: EvidenceGroupId,
    pub context: PhysicalContext,
    pub settings: Settings,
    pub combination: SettingCombination,
}

impl EvidenceImage {
    pub(crate) fn point(&self) -> AssessedPoint {
        AssessedPoint {
            settings: self.combination.clone(),
            firmware: Some(self.context.firmware.clone()),
            wb_mode: Some(self.context.wb_mode.clone()),
        }
    }
}

pub(crate) struct Evidence {
    pub pool: LookPool,
    pub images: Vec<EvidenceImage>,
    pub assessment_groups: BTreeSet<EvidenceGroupId>,
    pub training_groups: BTreeSet<EvidenceGroupId>,
    pub holdout_snapshot: Vec<DependencyGeneration>,
    pub membership_limitation: Option<String>,
}

pub(crate) fn context_of(image: &PoolImage) -> Option<PhysicalContext> {
    pool::physical_context(image)
}

pub(crate) fn pinned_modes(evidence: &Evidence) -> crate::assessment::PinnedModes {
    let mut pinned = crate::assessment::PinnedModes::default();
    for image in &evidence.images {
        if !pinned.firmware.contains(&image.context.firmware) {
            pinned.firmware.push(image.context.firmware.clone());
        }
        if !pinned.wb_modes.contains(&image.context.wb_mode) {
            pinned.wb_modes.push(image.context.wb_mode.clone());
        }
    }
    pinned
}

pub(crate) fn points(evidence: &Evidence) -> Vec<AssessedPoint> {
    points_of(&evidence.images)
}

pub(crate) fn points_of<'a>(
    images: impl IntoIterator<Item = &'a EvidenceImage>,
) -> Vec<AssessedPoint> {
    let mut points = Vec::new();
    for image in images {
        let point = image.point();
        if !points.contains(&point) {
            points.push(point);
        }
    }
    points.sort();
    points
}

/// The look-affecting controls the image actually recorded.
pub(crate) fn complete_combination(
    image: &PoolImage,
    epoch: &looklab_schema::Epoch,
) -> Option<SettingCombination> {
    let mut combination = SettingCombination::new();
    for control in &epoch.controls {
        if !control.look_affecting {
            continue;
        }
        let value = image.settings.get(&control.key)?;
        combination.insert(control.key.clone(), setting_value(value));
    }
    Some(combination)
}

fn setting_value(value: &looklab_model::realization::ControlValue) -> SettingValue {
    match value {
        looklab_model::realization::ControlValue::Step(step) => SettingValue::Step(*step),
        looklab_model::realization::ControlValue::Enum(value) => SettingValue::Enum(value.clone()),
        looklab_model::realization::ControlValue::Bool(value) => SettingValue::Bool(*value),
    }
}

/// Verify all three fit inventories against the immutable image identities. An
/// empty assessment inventory is meaningful only when the training inventory
/// itself is established.
async fn verify_membership(
    conn: &mut sqlx::SqliteConnection,
    membership: &EvidenceMembership,
    identities: &BTreeMap<ImageRef, (HoldoutUnit, EvidenceGroupId)>,
) -> Result<bool> {
    if membership.blobs.is_empty()
        || membership.groups.is_empty()
        || membership.roles.is_empty()
        || !membership.evaluated_images.is_empty()
        || !membership.evaluated_contributions.is_empty()
        || !membership
            .blobs
            .iter()
            .any(|blob| blob.role == EvidenceRole::Training)
    {
        return Ok(false);
    }
    let groups: BTreeMap<_, _> = membership
        .groups
        .iter()
        .map(|group| (&group.group, group.role))
        .collect();
    let roles: BTreeMap<_, _> = membership
        .roles
        .iter()
        .map(|role| (role.contribution.as_str(), role.role))
        .collect();
    let blobs: BTreeMap<_, _> = membership
        .blobs
        .iter()
        .map(|blob| (&blob.image, blob))
        .collect();
    if groups.len() != membership.groups.len()
        || roles.len() != membership.roles.len()
        || blobs.len() != membership.blobs.len()
        || identities.len() != blobs.len()
    {
        return Ok(false);
    }
    let rows: Vec<(String, String, Vec<u8>)> = sqlx::query_as(
        "SELECT i.id, i.contribution_id, i.samples_hash FROM json_each(?) refs
         JOIN contribution_images i ON i.id = refs.value",
    )
    .bind(serde_json::to_string(&blobs.keys().collect::<Vec<_>>())?)
    .fetch_all(&mut *conn)
    .await?;
    let mut observed_groups = BTreeSet::new();
    let mut observed_roles = BTreeMap::<String, BTreeSet<EvidenceRole>>::new();
    if rows.len() != blobs.len() {
        return Ok(false);
    }
    for (image, contribution, hash) in rows {
        let image = ImageRef::new(image).map_err(|error| WorkerError::Data(error.to_string()))?;
        let Some(blob) = blobs.get(&image) else {
            return Ok(false);
        };
        let Some((_, group)) = identities.get(&image) else {
            return Ok(false);
        };
        if groups.get(group) != Some(&blob.role) || hash.as_slice() != blob.samples_hash.as_bytes()
        {
            return Ok(false);
        }
        observed_groups.insert(group);
        observed_roles
            .entry(contribution)
            .or_default()
            .insert(blob.role);
    }
    Ok(observed_groups.len() == groups.len()
        && observed_roles.len() == roles.len()
        && observed_roles.iter().all(|(contribution, observed)| {
            roles.get(contribution.as_str()).is_some_and(|role| {
                observed.contains(role)
                    && (!observed.contains(&EvidenceRole::Training)
                        || *role == EvidenceRole::Training)
            })
        }))
}

pub(crate) async fn load(
    pool: &SqlitePool,
    config: &WorkerConfig,
    candidate: &BodyRealizationVersionId,
    membership: Option<&EvidenceMembership>,
    fit_rows: Option<&BTreeSet<ImageRef>>,
    loaded: &super::artifacts::LoadedRealization,
    reassess_selected: bool,
) -> Result<Evidence> {
    let revision = &loaded.revision;
    let look = looklab_upload::LookSlug::new(candidate.target.family.as_str())
        .map_err(|_| WorkerError::Data("candidate family is not a Look slug".to_owned()))?;
    let look_pool = pool::build(
        pool,
        config,
        &candidate.realization.body,
        &look,
        &candidate.realization,
        &EvidenceScope::Experimental,
    )
    .await?;
    let epoch = look_pool
        .resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == candidate.realization.epoch.get())
        .ok_or_else(|| WorkerError::Data("candidate epoch is not in the body schema".to_owned()))?;
    let mut conn = pool.begin().await?;
    let identity = HoldoutIdentity::load(&mut conn).await?;
    let body = &candidate.realization.body;
    let original: BTreeMap<_, _> = membership
        .into_iter()
        .flat_map(|m| &m.blobs)
        .map(|blob| (blob.image.clone(), blob.role))
        .collect();
    let original_refs = original.keys().cloned().collect();
    let original_units = identity
        .read_images(&mut conn, body, &original_refs)
        .await?;
    let mut established = match membership {
        Some(membership) => verify_membership(&mut conn, membership, &original_units).await?,
        None => false,
    };
    let target_pin = model_store::family_calibration_pin(&mut conn, &candidate.target).await?;
    let body_pin =
        model_store::body_state_calibration(&mut conn, body, revision.body_state_version).await?;
    let calibrated = target_pin.is_some() || body_pin.is_some();
    let native_stage = revision
        .artifacts
        .iter()
        .any(|artifact| artifact.role == looklab_schema::ArtifactRole::NativeWarmState);
    // FitResume.fit_rows is the weighted admitted training inventory, whereas
    // membership marks the entire pre-fit partition, including unused rows.
    let actual_fit_rows: BTreeSet<ImageRef> =
        if let Some(fit_rows) = fit_rows {
            if native_stage {
                let ids: Vec<String> = sqlx::query_scalar(
                "SELECT i.id FROM json_each(?) refs JOIN contribution_images i ON i.id = refs.value
                 JOIN contributions c ON c.id = i.contribution_id WHERE c.intent = 'native'",
            ).bind(serde_json::to_string(fit_rows)?).fetch_all(&mut *conn).await?;
                ids.into_iter()
                    .map(ImageRef::new)
                    .collect::<std::result::Result<_, _>>()
                    .map_err(|error| WorkerError::Data(error.to_string()))?
            } else {
                fit_rows.clone()
            }
        } else {
            BTreeSet::new()
        };
    let mut proven_training_refs = actual_fit_rows.clone();
    let mut training_refs_set: BTreeSet<_> = original
        .iter()
        .filter(|(_, role)| **role == EvidenceRole::Training)
        .map(|(image, _)| image.clone())
        .collect();
    let excluded_refs: BTreeSet<_> = original
        .iter()
        .filter(|(_, role)| **role == EvidenceRole::Excluded)
        .map(|(image, _)| image.clone())
        .collect();
    let mut calibration_groups = BTreeSet::new();
    let mut calibration_captures = BTreeSet::new();
    for pin in [target_pin, body_pin.filter(|pin| Some(*pin) != target_pin)]
        .into_iter()
        .flatten()
    {
        if let Some(calibration) = model_store::calibration_version(&mut conn, pin).await? {
            training_refs_set.extend(training_refs(&calibration.evidence.blobs).cloned());
            proven_training_refs.extend(training_refs(&calibration.evidence.blobs).cloned());
            calibration_groups.extend(
                calibration
                    .evidence
                    .groups
                    .iter()
                    .filter(|group| group.role == EvidenceRole::Training)
                    .map(|group| group.group.clone()),
            );
            calibration_captures.extend(calibration.capture_ids);
            if calibration.evidence.blobs.is_empty()
                || calibration.evidence.groups.is_empty()
                || calibration.evidence.roles.is_empty()
            {
                established = false;
            }
        } else {
            established = false;
        }
    }
    let family_dependencies =
        model_store::dependencies(&mut conn, "family_head", &candidate.target.to_key()).await?;
    let dependency_images = |deps: &[DependencyRef]| -> BTreeSet<ImageRef> {
        deps.iter()
            .filter(|dep| dep.kind == DependencyKind::Image)
            .filter_map(|dep| ImageRef::new(dep.target.as_str()).ok())
            .collect()
    };
    let revision_images = dependency_images(&revision.dependencies);
    established &= !actual_fit_rows.is_empty() && actual_fit_rows.is_subset(&revision_images);
    let family_images = dependency_images(&family_dependencies);
    let body_dependencies = model_store::body_state(&mut conn, body, revision.body_state_version)
        .await?
        .map_or_else(Vec::new, |state| state.dependencies);
    let body_images = dependency_images(&body_dependencies);
    // Without a calibration membership, body-state dependencies may have
    // contributed to fitted coefficients; do not infer an independent group
    // from their absence in the local realization's membership.
    if body_pin.is_none() {
        training_refs_set.extend(
            body_images
                .iter()
                .filter(|image| {
                    revision.estimator != model_store::RealizationEstimator::ComponentJoint
                        || original.get(*image) != Some(&EvidenceRole::Assessment)
                })
                .cloned(),
        );
    }
    // Family-update dependencies include release-reserved rows as well as
    // training rows. Only that very fit can prove which of its own rows were
    // reserved; a conditional candidate cannot relabel family evidence.
    for image in &family_images {
        if revision.estimator != model_store::RealizationEstimator::FamilyUpdate
            || original.get(image) != Some(&EvidenceRole::Assessment)
        {
            training_refs_set.insert(image.clone());
        }
    }
    // Unknown revision dependencies may be training in other member fits.
    // They can never serve as independent reassessment evidence.
    let unknown: BTreeSet<_> = revision_images
        .iter()
        .filter(|image| !original.contains_key(*image))
        .cloned()
        .collect();
    let training_rows = identity
        .read_images(&mut conn, body, &training_refs_set)
        .await?;
    let unknown_rows = identity.read_images(&mut conn, body, &unknown).await?;
    let excluded_rows = identity
        .read_images(&mut conn, body, &excluded_refs)
        .await?;
    let blocked_groups: BTreeSet<_> = training_rows
        .values()
        .chain(unknown_rows.values())
        .chain(excluded_rows.values())
        .map(|(_, group)| group.clone())
        .chain(calibration_groups)
        .collect();
    let blocked_units: BTreeSet<_> = training_rows
        .values()
        .chain(unknown_rows.values())
        .chain(excluded_rows.values())
        .map(|(unit, _)| *unit)
        .collect();
    let original_all_units: BTreeSet<_> = original_units
        .values()
        .chain(training_rows.values())
        .chain(unknown_rows.values())
        .map(|(unit, _)| *unit)
        .collect();
    let original_all_groups: BTreeSet<_> = original_units
        .values()
        .map(|(_, group)| group.clone())
        .collect();
    let contribution_refs: BTreeSet<_> = membership
        .into_iter()
        .flat_map(|m| &m.roles)
        .map(|role| role.contribution.as_str())
        .collect();
    let revision_contributions: BTreeSet<_> = revision
        .dependencies
        .iter()
        .chain(&family_dependencies)
        .chain(&body_dependencies)
        .filter(|dep| dep.kind == DependencyKind::Contribution)
        .map(|dep| dep.target.as_str())
        .collect();
    let created_at: i64 =
        sqlx::query_scalar("SELECT created_at FROM model_realization_revisions WHERE id = ?")
            .bind(revision.id.as_str())
            .fetch_one(&mut *conn)
            .await?;
    // A later contribution, not merely a later assessment timestamp, is
    // required in addition to the exact fit inventory and disjoint identities.
    let new_contributions: BTreeSet<String> = if reassess_selected {
        sqlx::query_scalar::<_, String>(
            "SELECT id FROM contributions WHERE body_id = ? AND created_at > ?",
        )
        .bind(body.as_str())
        .bind(created_at)
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect()
    } else {
        BTreeSet::new()
    };
    let mut images = Vec::new();
    let mut assessment_groups = BTreeSet::new();
    let mut training_groups = BTreeSet::new();
    let mut holdout_credentials = BTreeSet::new();
    let mut nuisance_veto = BTreeSet::new();
    let mut fitted_units = BTreeSet::new();
    let mut seen_fit_rows = BTreeSet::new();
    for image in &look_pool.images {
        if loaded.capture_nuisance(image.capture_id()).is_some() {
            nuisance_veto.insert(crate::model_fit::evidence_group(image)?);
            fitted_units.insert(identity.unit(image)?);
        }
    }
    for (pool_index, image) in look_pool.images.iter().enumerate() {
        if !image.is_eligible() {
            continue;
        }
        let image_ref = ImageRef::new(image.image.id.as_str())
            .map_err(|error| WorkerError::Data(error.to_string()))?;
        // An eligible original dependency missing from the candidate inventory
        // is positive evidence of incompleteness, not a new holdout.
        if revision_images.contains(&image_ref) && !original.contains_key(&image_ref) {
            established = false;
        }
        let recorded = crate::model_fit::evidence_group(image)?;
        let unit = identity.unit(image)?;
        let group = if calibrated {
            unit.group()?
        } else {
            recorded.clone()
        };
        let independent = !blocked_groups.contains(&recorded)
            && !nuisance_veto.contains(&recorded)
            && !calibration_captures.contains(&image.capture_id())
            && (!calibrated || unit_independent(unit, &blocked_units, &fitted_units));
        let role = original.get(&image_ref);
        let is_training = proven_training_refs.contains(&image_ref);
        if role == Some(&EvidenceRole::Assessment) && nuisance_veto.contains(&recorded) {
            established = false;
        }
        let new = reassess_selected
            && role.is_none()
            && !revision_images.contains(&image_ref)
            && !family_images.contains(&image_ref)
            && !body_images.contains(&image_ref)
            && !contribution_refs.contains(image.contribution.id.as_str())
            && !revision_contributions.contains(image.contribution.id.as_str())
            && new_contributions.contains(image.contribution.id.as_str())
            && !original_all_units.contains(&unit)
            && !original_all_groups.contains(&recorded)
            && !fitted_units.contains(&unit);
        let is_assessment = !is_training
            && independent_assessment(
                role.copied(),
                new,
                independent,
                !calibrated || unit.is_reserved(),
            );
        if !is_training && !is_assessment {
            continue;
        }
        let credential = IdentityResolutionRef::new(image.credential.id.as_str())
            .map_err(|error| WorkerError::Data(error.to_string()))?;
        holdout_credentials.insert(DependencyRef::required(
            DependencyKind::IdentityResolution,
            DependencyTarget::identity_resolution(&credential),
        ));
        holdout_credentials.insert(DependencyRef::required(
            DependencyKind::Image,
            DependencyTarget::image(&image_ref),
        ));
        let contribution = looklab_schema::ContributionRef::new(image.contribution.id.as_str())
            .map_err(|error| WorkerError::Data(error.to_string()))?;
        holdout_credentials.insert(DependencyRef::required(
            DependencyKind::Contribution,
            DependencyTarget::contribution(&contribution),
        ));
        if !image.admitted.iter().any(|admitted| *admitted) {
            continue;
        }
        let Some(context) = context_of(image) else {
            continue;
        };
        let Some(combination) = complete_combination(image, epoch) else {
            continue;
        };
        if actual_fit_rows.contains(&image_ref) {
            seen_fit_rows.insert(image_ref);
        }
        if is_training {
            training_groups.insert(group.clone());
            // Retain the training membership proof even when the native
            // endpoint did not certify this firmware for prediction.
        }
        if !loaded.model.can_predict_firmware(&context.firmware) {
            continue;
        }
        if !is_training {
            assessment_groups.insert(group.clone());
        }
        images.push(EvidenceImage {
            pool_index,
            group,
            context,
            settings: image.settings.clone(),
            combination,
        });
    }
    established &= seen_fit_rows == actual_fit_rows;
    // The current identity resolution of every same-body historical fit row,
    // including ones no longer present in the visible look pool, is part of
    // the overlap proof. Pin it in the same read transaction as unit mapping.
    if established {
        let historical_refs: BTreeSet<_> = original_units
            .keys()
            .chain(training_rows.keys())
            .chain(unknown_rows.keys())
            .cloned()
            .collect();
        let credentials: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT c.credential_id FROM json_each(?) refs
             JOIN contribution_images i ON i.id = refs.value
             JOIN contributions c ON c.id = i.contribution_id",
        )
        .bind(serde_json::to_string(&historical_refs)?)
        .fetch_all(&mut *conn)
        .await?;
        for credential in credentials {
            let credential = IdentityResolutionRef::new(credential)
                .map_err(|error| WorkerError::Data(error.to_string()))?;
            holdout_credentials.insert(DependencyRef::required(
                DependencyKind::IdentityResolution,
                DependencyTarget::identity_resolution(&credential),
            ));
        }
    }
    let pool_observed: BTreeSet<_> = look_pool
        .observation
        .dependencies
        .iter()
        .map(|entry| &entry.dependency)
        .collect();
    let (observed, historical): (Vec<_>, Vec<_>) = holdout_credentials
        .into_iter()
        .partition(|reference| pool_observed.contains(reference));
    let mut holdout_snapshot = look_pool.observation.snapshot_for(&observed)?;
    if !historical.is_empty() {
        holdout_snapshot.extend(
            model_store::observe_dependency_snapshot(
                &mut conn,
                &historical,
                crate::clock::now_unix(),
            )
            .await?,
        );
    }
    holdout_snapshot.sort_by(|left, right| left.dependency.cmp(&right.dependency));
    assessment_groups.retain(|group| !training_groups.contains(group));
    let membership_limitation = if !established {
        images.clear();
        training_groups.clear();
        assessment_groups.clear();
        Some("Exact immutable fit membership is missing, incomplete or contradictory; independent evidence is not established.".to_owned())
    } else if assessment_groups.is_empty() {
        Some(
            "Exact fit membership establishes no currently independent held-out evidence."
                .to_owned(),
        )
    } else {
        None
    };
    // No unclassified sibling may enter either report evaluation or the
    // training vector through an identity shared with a proven group.
    images.retain(|image| {
        training_groups.contains(&image.group) || assessment_groups.contains(&image.group)
    });
    drop(pool_observed);
    conn.commit().await?;
    Ok(Evidence {
        pool: look_pool,
        images,
        assessment_groups,
        training_groups,
        holdout_snapshot,
        membership_limitation,
    })
}

fn training_refs(blobs: &[EvidenceBlob]) -> impl Iterator<Item = &ImageRef> {
    blobs
        .iter()
        .filter(|blob| blob.role == EvidenceRole::Training)
        .map(|blob| &blob.image)
}

fn unit_independent(
    unit: HoldoutUnit,
    blocked: &BTreeSet<HoldoutUnit>,
    fitted: &BTreeSet<HoldoutUnit>,
) -> bool {
    !blocked.contains(&unit) && !fitted.contains(&unit)
}

fn independent_assessment(
    original_role: Option<EvidenceRole>,
    demonstrably_new: bool,
    disjoint: bool,
    declared_unit_reserved: bool,
) -> bool {
    disjoint
        && match original_role {
            Some(EvidenceRole::Assessment) => declared_unit_reserved,
            Some(EvidenceRole::Training | EvidenceRole::Excluded) => false,
            None => demonstrably_new,
        }
}

pub(crate) fn cell_for_scene(scene: looklab_color::Xyz) -> Option<CellId> {
    let input = looklab_model::LookInput::new(scene);
    cell_for_input(&input)
}

pub(crate) fn cell_for_input(input: &looklab_model::LookInput) -> Option<CellId> {
    CellId::new(format!("cell-{}", looklab_fit::model_error::cell(input))).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_roles_never_repartition_and_only_proven_new_rows_extend_assessment() {
        use EvidenceRole::*;
        assert!(!independent_assessment(Some(Training), false, true, true));
        assert!(!independent_assessment(Some(Excluded), true, true, true));
        assert!(!independent_assessment(None, false, true, true));
        assert!(independent_assessment(Some(Assessment), false, true, true));
        assert!(!independent_assessment(
            Some(Assessment),
            false,
            false,
            true
        ));
        assert!(!independent_assessment(
            Some(Assessment),
            false,
            true,
            false
        ));
        assert!(independent_assessment(None, true, true, false));
        assert!(!independent_assessment(None, true, false, true));
    }

    #[tokio::test]
    async fn complete_training_inventory_with_no_holdout_is_not_incomplete_or_repartitioned() {
        let dir = tempfile::tempdir().unwrap();
        let db = looklab_server::open_database(&dir.path().join("membership.sqlite"))
            .await
            .unwrap();
        let mut conn = db.acquire().await.unwrap();
        let credential = "00000000-0000-4000-8000-000000000002";
        let body = looklab_upload::BodyId::new("fujifilm/x-t5").unwrap();
        sqlx::query("INSERT INTO credentials (id, credential_id, webauthn_credential, created_at) VALUES (?, ?, '{}', 0)")
            .bind(credential).bind(credential.as_bytes()).execute(&mut *conn).await.unwrap();
        let contribution = looklab_server::ContributionId::new();
        sqlx::query(
            "INSERT INTO contributions
             (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind,
              intent, body_id, firmware_version, sim_key, settings, created_at)
             VALUES (?, ?, x'00', x'00', 'pow', 'library', 'native', ?, '1.00',
                     'classic_chrome', '[]', 0)",
        )
        .bind(contribution.as_str())
        .bind(credential)
        .bind(body.as_str())
        .execute(&mut *conn)
        .await
        .unwrap();
        let ids = [
            "00000000-0000-4000-8000-000000000010",
            "00000000-0000-4000-8000-000000000011",
        ];
        for (id, group) in ids.into_iter().zip(["training", "held-out"]) {
            sqlx::query("INSERT INTO contribution_images (id, contribution_id, samples_hash, n_samples, meta, rerender_group) VALUES (?, ?, ?, 1, ?, ?)")
                .bind(id).bind(contribution.as_str()).bind([7u8; 32].as_slice())
                .bind(r#"{"capture_month":{"year":2024,"month":1}}"#)
                .bind(group).execute(&mut *conn).await.unwrap();
        }
        let refs = ids.map(|id| ImageRef::new(id).unwrap());
        let identity = HoldoutIdentity::load(&mut conn).await.unwrap();
        let rows = identity
            .read_images(&mut conn, &body, &BTreeSet::from([refs[0].clone()]))
            .await
            .unwrap();
        let mut membership = EvidenceMembership {
            blobs: vec![EvidenceBlob {
                image: refs[0].clone(),
                samples_hash: looklab_schema::Sha256Hex::from_bytes([7; 32]),
                role: EvidenceRole::Training,
            }],
            groups: vec![model_store::EvidenceGroup {
                group: rows[&refs[0]].1.clone(),
                role: EvidenceRole::Training,
            }],
            roles: vec![model_store::EvidenceRoleAssignment {
                contribution: looklab_schema::ContributionRef::new(contribution.as_str()).unwrap(),
                role: EvidenceRole::Training,
            }],
            ..EvidenceMembership::default()
        };
        assert!(
            verify_membership(&mut conn, &membership, &rows)
                .await
                .unwrap()
        );
        assert!(
            !membership
                .groups
                .iter()
                .any(|group| group.role == EvidenceRole::Assessment)
        );
        let mut incomplete = membership.clone();
        incomplete.roles.clear();
        assert!(
            !verify_membership(&mut conn, &incomplete, &rows)
                .await
                .unwrap()
        );
        let mut rows = identity
            .read_images(&mut conn, &body, &BTreeSet::from(refs.clone()))
            .await
            .unwrap();
        membership.blobs.push(EvidenceBlob {
            image: refs[1].clone(),
            samples_hash: looklab_schema::Sha256Hex::from_bytes([7; 32]),
            role: EvidenceRole::Assessment,
        });
        membership.groups.push(model_store::EvidenceGroup {
            group: rows[&refs[1]].1.clone(),
            role: EvidenceRole::Assessment,
        });
        assert!(
            verify_membership(&mut conn, &membership, &rows)
                .await
                .unwrap()
        );
        let training_group = rows[&refs[0]].1.clone();
        rows.get_mut(&refs[1]).unwrap().1 = training_group;
        assert!(
            !verify_membership(&mut conn, &membership, &rows)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn serial_merge_removes_a_reserved_unit_that_overlaps_pinned_training() {
        let dir = tempfile::tempdir().unwrap();
        let pool = looklab_server::open_database(&dir.path().join("holdout.sqlite"))
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let body = looklab_upload::BodyId::new("fujifilm/x-t5").unwrap();
        let meta = r#"{"capture_month":{"year":2024,"month":1}}"#;
        let credentials = [
            "00000000-0000-4000-8000-000000000002",
            "00000000-0000-4000-8000-000000000003",
        ];
        let [reserved, trained] = credentials.map(|credential| {
            let id = looklab_server::CredentialId::try_from(credential.to_owned()).unwrap();
            looklab_server::admin::trust_id(&id).unwrap()
        });
        let independent = |identity: &HoldoutIdentity| {
            let candidate = identity.stored_unit(reserved, &body, meta).unwrap();
            let training = identity.stored_unit(trained, &body, meta).unwrap();
            let trained = BTreeSet::from([training]);
            candidate.is_reserved() && unit_independent(candidate, &trained, &BTreeSet::new())
        };
        assert!(independent(
            &HoldoutIdentity::load(&mut conn).await.unwrap()
        ));

        for credential in credentials {
            sqlx::query(
                "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
                 VALUES (?, ?, '{}', 0)",
            )
            .bind(credential)
            .bind(credential.as_bytes())
            .execute(&mut *conn)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO contributions
                 (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind,
                  serial_hmac, intent, body_id, firmware_version, sim_key, settings, created_at)
                 VALUES (?, ?, x'00', x'00', 'pow', 'library', ?, 'native', ?, '1.00',
                         'classic_chrome', '[]', 0)",
            )
            .bind(looklab_server::ContributionId::new().as_str())
            .bind(credential)
            .bind([1u8; 32].as_slice())
            .bind(body.as_str())
            .execute(&mut *conn)
            .await
            .unwrap();
        }
        let merged = HoldoutIdentity::load(&mut conn).await.unwrap();
        assert!(
            merged
                .stored_unit(reserved, &body, meta)
                .unwrap()
                .is_reserved()
        );
        assert!(!independent(&merged));
    }
}
