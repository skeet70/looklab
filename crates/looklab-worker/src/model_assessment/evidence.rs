// SPDX-License-Identifier: AGPL-3.0-or-later
//! Candidate evidence selection and the shared held-out group partition.

use std::collections::BTreeSet;

use looklab_model::realization::Settings;
use looklab_schema::{
    AssessedPoint, BodyRealizationVersionId, CellId, DependencyGeneration, DependencyKind,
    DependencyRef, DependencyTarget, IdentityResolutionRef, ImageRef, SettingCombination,
    SettingValue,
};
use looklab_server::model_store::{
    self, EvidenceBlob, EvidenceGroupId, EvidenceMembership, EvidenceRole,
    StoredRealizationRevision,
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

pub(crate) fn allowed_contributions(
    membership: Option<&EvidenceMembership>,
) -> BTreeSet<looklab_server::ContributionId> {
    let Some(membership) = membership else {
        return BTreeSet::new();
    };
    membership
        .roles
        .iter()
        .filter_map(|assignment| {
            looklab_server::ContributionId::try_from(assignment.contribution.as_str().to_owned())
                .ok()
        })
        .collect()
}

fn allowed_images(membership: Option<&EvidenceMembership>) -> BTreeSet<String> {
    membership
        .map(|membership| {
            membership
                .blobs
                .iter()
                .map(|blob| blob.image.as_str().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) async fn load(
    pool: &SqlitePool,
    config: &WorkerConfig,
    candidate: &BodyRealizationVersionId,
    revision: &StoredRealizationRevision,
    membership: Option<&EvidenceMembership>,
    reassess_selected: bool,
) -> Result<Evidence> {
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
    let calibration = {
        let mut conn = pool.acquire().await?;
        let target_pin = model_store::family_calibration_pin(&mut conn, &candidate.target).await?;
        let body_pin = model_store::body_state_calibration(
            &mut conn,
            &candidate.realization.body,
            revision.body_state_version,
        )
        .await?;
        let mut training_groups = BTreeSet::new();
        let mut training_images = BTreeSet::new();
        for pin in [target_pin, body_pin.filter(|pin| Some(*pin) != target_pin)]
            .into_iter()
            .flatten()
        {
            let calibration = model_store::calibration_version(&mut conn, pin)
                .await?
                .ok_or_else(|| {
                    WorkerError::Data("missing pinned calibration version".to_owned())
                })?;
            training_images.extend(training_refs(&calibration.evidence.blobs).cloned());
            training_groups.extend(
                calibration
                    .evidence
                    .groups
                    .into_iter()
                    .filter(|group| group.role == EvidenceRole::Training)
                    .map(|group| group.group),
            );
        }
        if target_pin.is_some() || body_pin.is_some() {
            if let Some(membership) = membership {
                training_images.extend(training_refs(&membership.blobs).cloned());
                training_groups.extend(
                    membership
                        .groups
                        .iter()
                        .filter(|group| group.role == EvidenceRole::Training)
                        .map(|group| group.group.clone()),
                );
            }
            for dependency in
                model_store::dependencies(&mut conn, "family_head", &candidate.target.to_key())
                    .await?
            {
                if dependency.kind == DependencyKind::Image {
                    training_images.insert(
                        ImageRef::new(dependency.target.as_str())
                            .map_err(|error| WorkerError::Data(error.to_string()))?,
                    );
                }
            }
            let identity = HoldoutIdentity::load(&mut conn).await?;
            let rows = identity
                .read_images(&mut conn, &candidate.realization.body, &training_images)
                .await?;
            let mut training_units = BTreeSet::new();
            for (unit, group) in rows.into_values() {
                training_units.insert(unit);
                training_groups.insert(group);
            }
            Some((identity, training_units, training_groups))
        } else {
            None
        }
    };
    let allowed = allowed_contributions(membership);
    let allowed_images = allowed_images(membership);
    let epoch = look_pool
        .resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == candidate.realization.epoch.get())
        .ok_or_else(|| {
            WorkerError::Data(format!(
                "epoch {} is not in the body schema",
                candidate.realization.epoch.get()
            ))
        })?;
    let mut images = Vec::new();
    let mut units = BTreeSet::new();
    let mut overlapped = BTreeSet::new();
    let mut holdout_credentials = BTreeSet::new();
    for (pool_index, image) in look_pool.images.iter().enumerate() {
        if !image.is_eligible() || !image.admitted.iter().any(|admitted| *admitted) {
            continue;
        }
        if !reassess_selected && !allowed.is_empty() && !allowed.contains(&image.contribution.id) {
            continue;
        }
        if !reassess_selected
            && !allowed_images.is_empty()
            && !allowed_images.contains(&image.image.id.as_str())
        {
            continue;
        }
        let Some(context) = context_of(image) else {
            continue;
        };
        let Some(combination) = complete_combination(image, epoch) else {
            continue;
        };
        let recorded = crate::model_fit::evidence_group(image)?;
        let group = if let Some((identity, _, trained_groups)) = &calibration {
            let unit = identity.unit(image)?;
            let credential = IdentityResolutionRef::new(image.credential.id.as_str())
                .map_err(|error| WorkerError::Data(error.to_string()))?;
            holdout_credentials.insert(DependencyRef::required(
                DependencyKind::IdentityResolution,
                DependencyTarget::identity_resolution(&credential),
            ));
            units.insert(unit);
            if trained_groups.contains(&recorded) {
                overlapped.insert(unit);
            }
            unit.group()?
        } else {
            recorded
        };
        images.push(EvidenceImage {
            pool_index,
            group,
            context,
            settings: image.settings.clone(),
            combination,
        });
    }
    if let Some((_, mut training, _)) = calibration {
        training.extend(overlapped);
        if membership.is_none() {
            training.extend(units.iter().copied().filter(|unit| !unit.is_reserved()));
        }
        let assessment_groups = reserved_independent_units(&units, &training)
            .map(HoldoutUnit::group)
            .collect::<std::result::Result<_, _>>()?;
        let training_groups = training
            .into_iter()
            .map(HoldoutUnit::group)
            .collect::<std::result::Result<_, _>>()?;
        let holdout_snapshot = look_pool
            .observation
            .snapshot_for(&holdout_credentials.into_iter().collect::<Vec<_>>())?;
        return Ok(Evidence {
            pool: look_pool,
            images,
            assessment_groups,
            training_groups,
            holdout_snapshot,
        });
    }
    let groups: BTreeSet<EvidenceGroupId> =
        images.iter().map(|image| image.group.clone()).collect();
    let group_list: Vec<EvidenceGroupId> = groups.iter().cloned().collect();
    let training_groups: BTreeSet<EvidenceGroupId> = if let Some(membership) = membership {
        membership
            .groups
            .iter()
            .filter(|group| group.role == EvidenceRole::Training)
            .map(|group| group.group.clone())
            .collect()
    } else {
        let assessment = crate::model_fit::assessment_partition(
            &looklab_schema::SubjectKey::for_realization(&candidate.realization),
            &group_list,
        );
        groups
            .iter()
            .filter(|group| !assessment.contains(*group))
            .cloned()
            .collect()
    };
    let assessment_groups: BTreeSet<EvidenceGroupId> = if reassess_selected {
        groups
            .iter()
            .filter(|group| !training_groups.contains(*group))
            .cloned()
            .collect()
    } else if let Some(membership) = membership
        && membership
            .groups
            .iter()
            .any(|group| group.role == EvidenceRole::Assessment)
    {
        membership
            .groups
            .iter()
            .filter(|group| group.role == EvidenceRole::Assessment)
            .map(|group| group.group.clone())
            .collect()
    } else {
        crate::model_fit::assessment_partition(
            &looklab_schema::SubjectKey::for_realization(&candidate.realization),
            &group_list,
        )
    };
    Ok(Evidence {
        pool: look_pool,
        images,
        assessment_groups,
        training_groups,
        holdout_snapshot: Vec::new(),
    })
}

fn training_refs(blobs: &[EvidenceBlob]) -> impl Iterator<Item = &ImageRef> {
    blobs
        .iter()
        .filter(|blob| blob.role == EvidenceRole::Training)
        .map(|blob| &blob.image)
}

fn reserved_independent_units<'a>(
    units: &'a BTreeSet<HoldoutUnit>,
    training: &'a BTreeSet<HoldoutUnit>,
) -> impl Iterator<Item = HoldoutUnit> + 'a {
    units
        .iter()
        .copied()
        .filter(|unit| units.len() > 1 && unit.is_reserved() && !training.contains(unit))
}

pub(crate) fn cell_for_scene(scene: looklab_color::Xyz) -> Option<CellId> {
    let input = looklab_model::LookInput::new(scene);
    CellId::new(format!("cell-{}", looklab_fit::model_error::cell(&input))).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_units_are_independent_only_if_the_pinned_fit_never_trained_on_them() {
        let identity = HoldoutIdentity::default();
        let body = looklab_upload::BodyId::new("fujifilm/x-t4").unwrap();
        let credential = looklab_trust::CredentialId::from_u128(1);
        let units: BTreeSet<_> = (2000..2030)
            .map(|year| {
                identity
                    .stored_unit(
                        credential,
                        &body,
                        &format!(r#"{{"capture_month":{{"year":{year},"month":5}}}}"#),
                    )
                    .unwrap()
            })
            .collect();
        assert_eq!(units.len(), 30);
        let training = BTreeSet::new();
        let reserved = reserved_independent_units(&units, &training)
            .next()
            .unwrap();
        assert_eq!(
            reserved_independent_units(&BTreeSet::from([reserved]), &training).count(),
            0
        );
        assert!(
            !reserved_independent_units(&units, &BTreeSet::from([reserved]))
                .any(|unit| unit == reserved)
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
            let other = identity
                .stored_unit(
                    trained,
                    &body,
                    r#"{"capture_month":{"year":2024,"month":2}}"#,
                )
                .unwrap();
            let units = BTreeSet::from([candidate, training, other]);
            let trained = BTreeSet::from([training]);
            candidate.is_reserved()
                && reserved_independent_units(&units, &trained).any(|unit| unit == candidate)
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
