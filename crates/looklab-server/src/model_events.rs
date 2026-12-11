// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeSet;

use looklab_schema::{
    BodyId, BodyRealizationId, ContributionRef, ControlEpochId, ControlSchema, DependencyKind,
    DependencyRef, DependencyTarget, IdentityResolutionRef, ImageRef, InvalidationReason, LookId,
    ModelSubject, RootAdmissionRef, RootWeightingRef, SimKey, StandingRef, SubjectKey,
};
use looklab_trust::Scope;
use serde::Serialize;
use sqlx::SqliteConnection;

use crate::ids::{ContributionId, ContributionImageId, CredentialId, RootAdmissionId};
use crate::model_store::{FitEvidenceWork, RealizationWorkPhase};
use crate::{model_store, store};

fn database_error(error: impl core::fmt::Display) -> sqlx::Error {
    sqlx::Error::Protocol(error.to_string())
}

async fn invalidate(
    conn: &mut SqliteConnection,
    dependency: DependencyRef,
    reason: InvalidationReason,
    now: i64,
) -> Result<(), sqlx::Error> {
    let affected = model_store::invalidate(conn, &dependency, reason, now)
        .await
        .map_err(database_error)?;
    finish_invalidation(conn, affected).await
}

async fn finish_invalidation(
    conn: &mut SqliteConnection,
    affected: model_store::InvalidationSummary,
) -> Result<(), sqlx::Error> {
    if affected.projections != 0
        || affected.family_heads != 0
        || affected.target_eligibilities != 0
        || affected.bundles != 0
        || affected.reports != 0
    {
        store::request_publication(conn).await?;
    }
    Ok(())
}

#[derive(Serialize)]
struct NativeRefitPayload<'a> {
    bodies: &'a [BodyId],
}

pub(crate) async fn request_refit(
    conn: &mut SqliteConnection,
    now: i64,
) -> Result<(), sqlx::Error> {
    let queued: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM jobs WHERE kind = ? AND status = 'queued' AND run_after <= ?
                       AND COALESCE(json_array_length(payload, '$.bodies'), 0) = 0)",
    )
    .bind(store::JobKind::NightlyRefit.as_str())
    .bind(now)
    .fetch_one(&mut *conn)
    .await?;
    if !queued {
        let payload =
            serde_json::to_string(&NativeRefitPayload { bodies: &[] }).map_err(database_error)?;
        store::enqueue_job(conn, store::JobKind::NightlyRefit, &payload, now).await?;
    }
    Ok(())
}

async fn contribution_changed(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    reason: InvalidationReason,
    now: i64,
) -> Result<(), sqlx::Error> {
    let work = receipt_subjects(conn, contribution).await?;
    invalidate_receipt(conn, contribution, reason, now).await?;
    wake_subjects(conn, work, now).await
}

fn contribution_dependency(id: &ContributionRef) -> DependencyRef {
    DependencyRef::required(
        DependencyKind::Contribution,
        DependencyTarget::contribution(id),
    )
}

async fn invalidate_receipt(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    reason: InvalidationReason,
    now: i64,
) -> Result<(), sqlx::Error> {
    let id = ContributionRef::new(contribution.as_str()).map_err(database_error)?;
    invalidate(conn, contribution_dependency(&id), reason, now).await?;
    let images: Vec<String> =
        sqlx::query_scalar("SELECT id FROM contribution_images WHERE contribution_id = ?")
            .bind(contribution.as_str())
            .fetch_all(&mut *conn)
            .await?;
    for image in images {
        let image = ImageRef::new(image).map_err(database_error)?;
        invalidate(
            conn,
            DependencyRef::required(DependencyKind::Image, DependencyTarget::image(&image)),
            reason,
            now,
        )
        .await?;
    }
    Ok(())
}

pub(crate) async fn record_photo_fit_scope(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    realization: &BodyRealizationId,
    native_family: Option<&LookId>,
    now: i64,
) -> Result<(), sqlx::Error> {
    model_store::note_fit_evidence(conn, realization, native_family, now)
        .await
        .map_err(database_error)?;
    let key = SubjectKey::for_realization(realization);
    set_photo_fit_scope(conn, contribution, Some(&key), native_family).await
}

async fn set_photo_fit_scope(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    key: Option<&SubjectKey>,
    native_family: Option<&LookId>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO model_photo_fit_scopes (contribution_id, realization_key, native_family)
         VALUES (?, ?, ?) ON CONFLICT(contribution_id) DO UPDATE
         SET realization_key = excluded.realization_key, native_family = excluded.native_family",
    )
    .bind(contribution.as_str())
    .bind(key.map(SubjectKey::as_str))
    .bind(native_family.map(LookId::as_str))
    .execute(conn)
    .await?;
    Ok(())
}

pub(crate) async fn rebind_photo_fit_scopes(
    conn: &mut SqliteConnection,
    body: &BodyId,
    schema: Option<&ControlSchema>,
    now: i64,
) -> Result<(), sqlx::Error> {
    let contributions: Vec<(String, String, String, bool)> = sqlx::query_as(
        "SELECT c.id, c.firmware_version, c.sim_key, c.intent = ?2
         FROM contributions c
         WHERE c.body_id = ?1 AND c.status IN ('pending', 'accepted') AND c.render_class = 'colour'
           AND c.intent != ?3 AND EXISTS (
               SELECT 1 FROM contribution_images i
               WHERE i.contribution_id = c.id AND i.status != 'quarantined')",
    )
    .bind(body.as_str())
    .bind(store::IntentKind::Native.as_str())
    .bind(store::IntentKind::Card.as_str())
    .fetch_all(&mut *conn)
    .await?;
    for (id, firmware, sim, native) in contributions {
        let contribution = ContributionId::try_from(id).map_err(database_error)?;
        let sim = SimKey::new(&sim).map_err(database_error)?;
        let scope = schema
            .and_then(|schema| schema.resolve_firmware(&firmware))
            .and_then(|resolved| {
                let epoch = resolved.epoch;
                epoch
                    .native_sim(&sim)
                    .map(|mapping| (epoch.id, &mapping.look))
            });
        let (key, family) = if let Some((epoch, family)) = scope {
            let subject = ModelSubject::BodyRealization {
                realization: BodyRealizationId {
                    body: body.clone(),
                    epoch: ControlEpochId::new(epoch),
                    native_sim: sim,
                },
            };
            model_store::register_subject(conn, &subject, now)
                .await
                .map_err(database_error)?;
            (Some(subject.key()), native.then_some(family))
        } else {
            (None, None)
        };
        set_photo_fit_scope(conn, &contribution, key.as_ref(), family).await?;
    }
    Ok(())
}

async fn receipt_subjects(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
) -> Result<BTreeSet<FitEvidenceWork>, sqlx::Error> {
    let rows: Vec<(String, i64, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT s.body, s.epoch, s.native_sim, p.native_family, p.native_family IS NOT NULL
         FROM model_photo_fit_scopes p JOIN model_subjects s ON s.key = p.realization_key
         WHERE p.contribution_id = ?1
         UNION
         SELECT s.body, s.epoch, s.native_sim, CASE WHEN c.intent = ?2 THEN
             COALESCE(i.family, (
                 SELECT r.family FROM model_realization_revisions r
                 WHERE r.subject_key = s.key ORDER BY r.version DESC LIMIT 1
             ))
         END, c.intent = ?2
         FROM contributions c
         JOIN contribution_images i ON i.contribution_id = c.id
         JOIN model_subjects s ON s.body = c.body_id
                              AND s.native_sim = COALESCE(i.native_sim, c.sim_key)
         WHERE c.id = ?1 AND c.render_class = 'colour' AND c.intent != ?3
           AND NOT EXISTS (SELECT 1 FROM contribution_images pi WHERE pi.contribution_id = c.id
                           AND json_type(pi.meta, '$.dynamic_range_priority') = 'object')
           AND NOT EXISTS (SELECT 1 FROM model_photo_fit_scopes WHERE contribution_id = c.id)",
    )
    .bind(contribution.as_str())
    .bind(store::IntentKind::Native.as_str())
    .bind(store::IntentKind::Card.as_str())
    .fetch_all(&mut *conn)
    .await?;
    let mut subjects = BTreeSet::new();
    for (body, epoch, sim, family, native) in rows {
        let realization = BodyRealizationId {
            body: BodyId::new(&body).map_err(database_error)?,
            epoch: ControlEpochId::new(u32::try_from(epoch).map_err(database_error)?),
            native_sim: SimKey::new(&sim).map_err(database_error)?,
        };
        let family = family
            .as_deref()
            .map(LookId::new)
            .transpose()
            .map_err(database_error)?;
        let work = if native && family.is_none() {
            FitEvidenceWork::Realization(realization, RealizationWorkPhase::Native)
        } else {
            model_store::fit_evidence_work(conn, &realization, family.as_ref())
                .await
                .map_err(database_error)?
        };
        subjects.insert(work);
    }
    Ok(subjects)
}

async fn wake_subjects(
    conn: &mut SqliteConnection,
    subjects: BTreeSet<FitEvidenceWork>,
    now: i64,
) -> Result<(), sqlx::Error> {
    if !subjects.is_empty() {
        for subject in subjects {
            model_store::advance_fit_evidence_work(conn, subject, now)
                .await
                .map_err(database_error)?;
        }
        request_refit(conn, now).await?;
    }
    Ok(())
}

pub(crate) struct ExcludedReceiptImages {
    pub contribution: ContributionId,
    pub images: Vec<ContributionImageId>,
    pub exhausted: bool,
}

pub(crate) async fn excluded_images(
    conn: &mut SqliteConnection,
    changes: Vec<ExcludedReceiptImages>,
    now: i64,
) -> Result<(), sqlx::Error> {
    let mut subjects = BTreeSet::new();
    for change in changes {
        subjects.extend(receipt_subjects(conn, &change.contribution).await?);
        for image in change.images {
            let image = ImageRef::new(image.as_str()).map_err(database_error)?;
            invalidate(
                conn,
                DependencyRef::required(DependencyKind::Image, DependencyTarget::image(&image)),
                InvalidationReason::Exclusion,
                now,
            )
            .await?;
        }
        if change.exhausted {
            let id = ContributionRef::new(change.contribution.as_str()).map_err(database_error)?;
            invalidate(
                conn,
                contribution_dependency(&id),
                InvalidationReason::Exclusion,
                now,
            )
            .await?;
            contribution_identity_changed(conn, &change.contribution, now).await?;
        }
    }
    wake_subjects(conn, subjects, now).await
}

pub(crate) async fn contribution_withdrawn(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    now: i64,
) -> Result<(), sqlx::Error> {
    crate::root_context::withdraw(conn, contribution, now).await?;
    contribution_changed(conn, contribution, InvalidationReason::Withdrawal, now).await?;
    contribution_identity_changed(conn, contribution, now).await
}

/// Invalidates the identity-resolution dependency of a removed deferred serial link.
pub async fn contribution_identity_changed(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    now: i64,
) -> Result<(), sqlx::Error> {
    let row: Option<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT credential_id, serial_hmac FROM contributions
         WHERE id = ? AND serial_hmac IS NOT NULL AND render_class = 'monochrome'",
    )
    .bind(contribution.as_str())
    .fetch_optional(&mut *conn)
    .await?;
    let Some((credential, hmac)) = row else {
        return Ok(());
    };
    let connects_another: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM contributions
         WHERE serial_hmac = ? AND credential_id != ?)",
    )
    .bind(&hmac)
    .bind(&credential)
    .fetch_one(&mut *conn)
    .await?;
    if !connects_another {
        return Ok(());
    }
    let credential = CredentialId::try_from(credential).map_err(database_error)?;
    for member in identity_members(conn, &credential).await? {
        invalidate_identity(
            conn,
            &member,
            InvalidationReason::StandingReinterpretation,
            now,
        )
        .await?;
    }
    request_refit(conn, now).await
}

pub(crate) async fn schema_receipt_reinterpreted(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    now: i64,
) -> Result<(), sqlx::Error> {
    let subjects = receipt_subjects(conn, contribution).await?;
    set_photo_fit_scope(conn, contribution, None, None).await?;
    wake_subjects(conn, subjects, now).await
}

pub(crate) async fn contribution_rejected(
    conn: &mut SqliteConnection,
    contribution: &ContributionId,
    now: i64,
) -> Result<(), sqlx::Error> {
    contribution_changed(conn, contribution, InvalidationReason::Exclusion, now).await?;
    contribution_identity_changed(conn, contribution, now).await
}

pub(crate) async fn root_revoked(
    conn: &mut SqliteConnection,
    root: &RootAdmissionId,
    now: i64,
) -> Result<(), sqlx::Error> {
    let id = RootAdmissionRef::new(root.as_str()).map_err(database_error)?;
    invalidate(
        conn,
        DependencyRef::required(
            DependencyKind::RootAdmission,
            DependencyTarget::root_admission(&id),
        ),
        InvalidationReason::RootRevocation,
        now,
    )
    .await?;
    let contribution: String =
        sqlx::query_scalar("SELECT contribution_id FROM root_admissions WHERE id = ?")
            .bind(root.as_str())
            .fetch_one(&mut *conn)
            .await?;
    let contribution = ContributionId::try_from(contribution).map_err(database_error)?;
    let work = receipt_subjects(conn, &contribution).await?;
    wake_subjects(conn, work, now).await?;
    request_refit(conn, now).await
}

pub(crate) async fn standing_changed(
    conn: &mut SqliteConnection,
    credential: &CredentialId,
    reason: InvalidationReason,
    now: i64,
) -> Result<(), sqlx::Error> {
    let id = StandingRef::new(credential.as_str()).map_err(database_error)?;
    invalidate(
        conn,
        DependencyRef::required(DependencyKind::Standing, DependencyTarget::standing(&id)),
        reason,
        now,
    )
    .await?;
    if reason == InvalidationReason::StandingRevocation {
        let mut work = BTreeSet::new();
        for contribution in active_evidence_receipts(conn, credential).await? {
            work.extend(receipt_subjects(conn, &contribution).await?);
        }
        wake_subjects(conn, work, now).await?;
    }
    request_refit(conn, now).await
}

async fn active_evidence_receipts(
    conn: &mut SqliteConnection,
    credential: &CredentialId,
) -> Result<Vec<ContributionId>, sqlx::Error> {
    let contributions: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM contributions
         WHERE credential_id = ? AND status IN ('pending', 'accepted') AND render_class = 'colour'",
    )
    .bind(credential.as_str())
    .fetch_all(&mut *conn)
    .await?;
    contributions
        .into_iter()
        .map(|id| ContributionId::try_from(id).map_err(database_error))
        .collect()
}

pub(crate) async fn credential_evidence_changed(
    conn: &mut SqliteConnection,
    credential: &CredentialId,
    action: looklab_publish::CredentialEvidenceAction,
    now: i64,
) -> Result<(), sqlx::Error> {
    let contributions = active_evidence_receipts(conn, credential).await?;
    let mut work = BTreeSet::new();
    for contribution in &contributions {
        work.extend(receipt_subjects(conn, contribution).await?);
    }
    if action == looklab_publish::CredentialEvidenceAction::Exclude {
        for contribution in contributions {
            invalidate_receipt(
                conn,
                &contribution,
                InvalidationReason::EvidenceEligibilityChanged,
                now,
            )
            .await?;
        }
    }
    wake_subjects(conn, work, now).await
}

async fn invalidate_identity(
    conn: &mut SqliteConnection,
    credential: &CredentialId,
    reason: InvalidationReason,
    now: i64,
) -> Result<(), sqlx::Error> {
    let id = IdentityResolutionRef::new(credential.as_str()).map_err(database_error)?;
    invalidate(
        conn,
        DependencyRef::required(
            DependencyKind::IdentityResolution,
            DependencyTarget::identity_resolution(&id),
        ),
        reason,
        now,
    )
    .await
}

pub(crate) struct IdentityPartition {
    credential: CredentialId,
    members: std::collections::BTreeSet<CredentialId>,
}

pub(crate) async fn identity_members(
    conn: &mut SqliteConnection,
    credential: &CredentialId,
) -> Result<std::collections::BTreeSet<CredentialId>, sqlx::Error> {
    let members: Vec<String> = sqlx::query_scalar(
        "WITH RECURSIVE linked(credential_id) AS (
             SELECT ?
             UNION
             SELECT other.credential_id
             FROM linked
             JOIN contributions own ON own.credential_id = linked.credential_id
             JOIN contributions other ON other.serial_hmac = own.serial_hmac
             WHERE own.serial_hmac IS NOT NULL
         )
         SELECT credential_id FROM linked ORDER BY credential_id",
    )
    .bind(credential.as_str())
    .fetch_all(&mut *conn)
    .await?;
    members
        .into_iter()
        .map(|member| CredentialId::try_from(member).map_err(database_error))
        .collect()
}

pub(crate) async fn prepare_serial_link(
    conn: &mut SqliteConnection,
    credential: &CredentialId,
    serial_hmac: Option<&[u8]>,
) -> Result<Option<IdentityPartition>, sqlx::Error> {
    let Some(hmac) = serial_hmac else {
        return Ok(None);
    };
    let connects_another: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM contributions
         WHERE serial_hmac = ? AND credential_id != ?)",
    )
    .bind(hmac)
    .bind(credential.as_str())
    .fetch_one(&mut *conn)
    .await?;
    if !connects_another {
        return Ok(None);
    }
    Ok(Some(IdentityPartition {
        credential: credential.clone(),
        members: identity_members(conn, credential).await?,
    }))
}

pub(crate) async fn finish_identity_link(
    conn: &mut SqliteConnection,
    previous: Option<IdentityPartition>,
    now: i64,
) -> Result<(), sqlx::Error> {
    let Some(previous) = previous else {
        return Ok(());
    };
    let current = identity_members(conn, &previous.credential).await?;
    if previous.members != current {
        for credential in previous.members.union(&current) {
            invalidate_identity(conn, credential, InvalidationReason::IdentityMerge, now).await?;
        }
        request_refit(conn, now).await?;
    }
    Ok(())
}

pub(crate) async fn root_admitted(
    conn: &mut SqliteConnection,
    scope: &Scope,
    contribution: &ContributionId,
    now: i64,
) -> Result<(), sqlx::Error> {
    let mut weightings: std::collections::BTreeSet<RootWeightingRef> =
        std::collections::BTreeSet::new();
    for rule in &scope.rules {
        if let Some(body) = &rule.body {
            weightings.insert(RootWeightingRef::body(body));
        }
        if let Some(look) = &rule.look {
            let family = LookId::new(look.as_str()).map_err(database_error)?;
            weightings.insert(RootWeightingRef::family(&family));
        }
        if rule.body.is_none() && rule.look.is_none() {
            weightings.insert(RootWeightingRef::global());
        }
    }
    for weighting in weightings {
        invalidate(
            conn,
            DependencyRef::required(
                DependencyKind::RootWeighting,
                DependencyTarget::root_weighting(&weighting),
            ),
            InvalidationReason::RootWeightingChange,
            now,
        )
        .await?;
    }
    let subjects = receipt_subjects(conn, contribution).await?;
    wake_subjects(conn, subjects, now).await?;
    request_refit(conn, now).await
}

pub(crate) async fn schema_reinterpreted(
    conn: &mut SqliteConnection,
    body: &BodyId,
    now: i64,
) -> Result<(), sqlx::Error> {
    let affected = model_store::invalidate_schema_versions(
        conn,
        body,
        &[],
        InvalidationReason::SchemaReinterpretation,
        now,
    )
    .await
    .map_err(database_error)?;
    finish_invalidation(conn, affected).await?;
    request_refit(conn, now).await
}
