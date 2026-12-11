// SPDX-License-Identifier: AGPL-3.0-or-later
//! Renderer evidence read from the uploaded sanitized metadata ([docs/07 §2]).
//!
//! The sanitizer keeps the JPEG's EXIF `Software` tag and the whitelisted
//! Fujifilm look fields, and drops the raw maker-note block. For a make whose
//! maker notes yield look fields, a non-empty `look` is the envelope's
//! maker-note evidence; the paired RAW's maker notes are not uploaded.

use looklab_meta::{EditorApp, Renderer, RendererEvidence, classify_renderer};
use looklab_schema::{
    BodyId, BodyRealizationId, ControlEpochId, ControlSchema, LookId, MappingProposal,
};
use looklab_upload::ManifestMetadata;
use looklab_upload::{CardDeclaration, ControlSettings, RenderClass};
use sqlx::{SqliteConnection, SqlitePool};

use crate::body_schema::{Bodies, ClassifiedRender, resolve_render};
use crate::ids::{ContributionId, CredentialId};
use crate::store::{self, IntentKind};

/// What intake does with one uploaded image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// A camera render, including an in-camera conversion or X RAW STUDIO.
    Camera,
    /// An external editor saved the JPEG, so its colours show that edit.
    Editor { app: EditorApp },
    /// The JPEG carries no camera settings the sanitizer recognized.
    Resaved,
}

impl Disposition {
    /// Client claims are not an input: only the whitelisted fields decide.
    pub fn of(metadata: &ManifestMetadata) -> Self {
        match classify_renderer(RendererEvidence {
            software: metadata.software.as_deref(),
            makernotes: metadata.look.is_some()
                || !looklab_meta::make_has_look_fields(metadata.make.as_deref()),
            raw_makernotes: false,
            raw_firmware: None,
        }) {
            Renderer::Camera => Self::Camera,
            Renderer::Editor { app } => Self::Editor { app },
            Renderer::Resaved { .. } => Self::Resaved,
        }
    }

    /// Whether intake keeps the image out of every scientific path.
    pub const fn excluded(self) -> bool {
        !matches!(self, Self::Camera)
    }

    /// The contributor-visible reason for an excluded image ([docs/07 §5]).
    pub fn reason(self) -> Option<String> {
        match self {
            Self::Camera => None,
            Self::Editor { app } => Some(format!(
                "Exported from {}. Edited exports measure your edit, not the camera's look. Use the original from the memory card.",
                app.name()
            )),
            Self::Resaved => Some(
                "This JPEG has no camera settings. Use the original from the memory card."
                    .to_owned(),
            ),
        }
    }
}

#[derive(sqlx::FromRow)]
struct WaitingContribution {
    id: String,
    credential_id: String,
    body_id: String,
    firmware_version: String,
    intent: String,
    sim_key: String,
    waiting: bool,
    retained: bool,
    deferred_until: Option<i64>,
    card: Option<String>,
    monochrome_authorized: bool,
    serial_hmac: Option<Vec<u8>>,
}

pub(crate) async fn resolve_waiting(
    pool: &SqlitePool,
    bodies: &Bodies,
    body: Option<&BodyId>,
) -> Result<(), sqlx::Error> {
    if body.is_some_and(|id| {
        bodies
            .get(id)
            .is_none_or(|record| record.schema.needs_mapping())
    }) {
        return Ok(());
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT version FROM community_snapshot_activation WHERE id = 1), 0)",
    )
    .fetch_one(&mut *tx)
    .await?;
    if u64::try_from(current).map_err(protocol)? != bodies.current_version().get() {
        return Ok(());
    }
    resolve_waiting_in(&mut tx, bodies, body, crate::db::now_unix()).await?;
    tx.commit().await
}

/// Resolves waiting contributions against the active snapshot supplied by the worker.
pub async fn resolve_unmapped_contributions(
    pool: &SqlitePool,
    bodies: &Bodies,
) -> Result<(), sqlx::Error> {
    resolve_waiting(pool, bodies, None).await
}

pub(crate) async fn resolve_waiting_in(
    conn: &mut SqliteConnection,
    bodies: &Bodies,
    body: Option<&BodyId>,
    now: i64,
) -> Result<(), sqlx::Error> {
    resolve_in(conn, bodies, body, None, now).await
}

struct Repair<'a> {
    previous: Option<&'a ControlSchema>,
    mapping: Option<&'a MappingProposal>,
}

impl Repair<'_> {
    fn affects(&self, row: &WaitingContribution) -> bool {
        self.mapping.is_none_or(|mapping| {
            (row.sim_key == mapping.sim_key.as_str()
                && self
                    .previous
                    .and_then(|schema| schema.resolve_firmware(&row.firmware_version))
                    .is_some_and(|resolved| resolved.epoch.id == mapping.epoch))
                || (row.retained && row.sim_key == looklab_schema::UNRESOLVED_SIM_WIRE)
        })
    }
}

pub(crate) async fn reinterpret_in(
    conn: &mut SqliteConnection,
    bodies: &Bodies,
    body: &BodyId,
    previous: Option<&ControlSchema>,
    mapping: Option<&MappingProposal>,
    now: i64,
) -> Result<(), sqlx::Error> {
    resolve_in(
        conn,
        bodies,
        Some(body),
        Some(Repair { previous, mapping }),
        now,
    )
    .await
}

async fn resolve_in(
    conn: &mut SqliteConnection,
    bodies: &Bodies,
    body: Option<&BodyId>,
    repair: Option<Repair<'_>>,
    now: i64,
) -> Result<(), sqlx::Error> {
    let version = i64::try_from(bodies.current_version().get()).map_err(protocol)?;
    let rows = sqlx::query_as::<_, WaitingContribution>(
        "WITH candidates(id) AS (
            SELECT contribution_id FROM unmapped_contributions
            WHERE waiting = 1 AND checked_snapshot_version < ?3
            UNION ALL
            SELECT c.id FROM contributions c LEFT JOIN unmapped_contributions w ON c.id = w.contribution_id
            WHERE ?4 AND c.body_id = ?2 AND COALESCE(w.waiting, 0) = 0
              AND (w.contribution_id IS NOT NULL OR c.status IN ('accepted', 'pending'))
         )
         SELECT c.id, c.credential_id, c.body_id, c.firmware_version, c.intent, c.card, c.sim_key,
                COALESCE(w.waiting, 0) AS waiting, w.contribution_id IS NOT NULL AS retained, c.deferred_until,
                c.monochrome_authorization IS NOT NULL AS monochrome_authorized,
                COALESCE(w.serial_hmac, c.serial_hmac) AS serial_hmac
         FROM candidates JOIN contributions c ON c.id = candidates.id
                         LEFT JOIN unmapped_contributions w ON c.id = w.contribution_id
         WHERE c.status != 'withdrawn' AND (c.deferred_until IS NULL OR c.deferred_until > ?1)
           AND (?2 IS NULL OR c.body_id = ?2)
           AND NOT EXISTS (SELECT 1 FROM contribution_rejections r WHERE r.contribution_id = c.id)
         ORDER BY c.id",
    )
    .bind(now)
    .bind(body.map(BodyId::as_str))
    .bind(version)
    .bind(repair.is_some())
    .fetch_all(&mut *conn)
    .await?;
    for row in rows {
        let reinterpret =
            !row.waiting && repair.as_ref().is_some_and(|repair| repair.affects(&row));
        if !row.waiting && !reinterpret {
            continue;
        }
        let body = BodyId::new(&row.body_id).map_err(protocol)?;
        let Some(record) = bodies
            .get(&body)
            .filter(|record| !record.schema.needs_mapping())
        else {
            if reinterpret {
                restore_waiting(conn, &row, version, now).await?;
                continue;
            }
            sqlx::query(
                "UPDATE unmapped_contributions SET checked_snapshot_version = ?
                 WHERE contribution_id = ? AND checked_snapshot_version < ?",
            )
            .bind(version)
            .bind(&row.id)
            .bind(version)
            .execute(&mut *conn)
            .await?;
            continue;
        };
        if reinterpret {
            let id = ContributionId::try_from(row.id.clone()).map_err(protocol)?;
            crate::model_events::schema_receipt_reinterpreted(conn, &id, now).await?;
        }
        let id = ContributionId::try_from(row.id).map_err(protocol)?;
        let credential = CredentialId::try_from(row.credential_id).map_err(protocol)?;
        let intent = IntentKind::from_db(&row.intent)
            .ok_or_else(|| protocol("unknown contribution intent"))?;
        let declaration: Option<CardDeclaration> = row
            .card
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(protocol)?;
        let card_family = match declaration {
            Some(CardDeclaration::Tagged(tag)) => {
                Some(LookId::new(tag.look_slug.as_str()).map_err(protocol)?)
            }
            _ => None,
        };
        let images: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, meta FROM contribution_images WHERE contribution_id = ? ORDER BY id",
        )
        .bind(id.as_str())
        .fetch_all(&mut *conn)
        .await?;
        let mut resolved: Option<(ClassifiedRender, ControlSettings)> = None;
        for (image, metadata) in images {
            let metadata: ManifestMetadata = serde_json::from_str(&metadata).map_err(protocol)?;
            let result = match Disposition::of(&metadata).reason() {
                Some(reason) => Err(reason),
                None => resolve_render(record, &row.firmware_version, intent == IntentKind::Card,
                    card_family.as_ref(), row.monochrome_authorized, &metadata)
                    .map_err(|reason| format!("Invalid camera settings: {reason}. Check the camera settings and send the original photo again.")),
            }.and_then(|candidate| {
                if resolved.as_ref().is_some_and(|first| first != &candidate) {
                    Err("Camera settings differ within this batch. Send photos with matching settings together.".to_owned())
                } else {
                    Ok(candidate)
                }
            });
            match result {
                Ok((render, settings)) => {
                    let source = serde_json::to_string(
                        &settings
                            .entries()
                            .iter()
                            .map(|entry| (&entry.key, entry.source))
                            .collect::<Vec<_>>(),
                    )
                    .map_err(protocol)?;
                    sqlx::query(
                        "UPDATE contribution_images SET status = 'pending', status_reason = NULL, rms_de = NULL,
                            render_class = ?, native_sim = ?, family = ?, mono_filter = ?, setting_source = ?
                         WHERE id = ?",
                    )
                    .bind(store::render_class_str(render.render_class))
                    .bind(render.native_sim.as_str())
                    .bind(render.family.as_str())
                    .bind(render.mono_filter.map(store::mono_filter_str))
                    .bind(source)
                    .bind(image)
                    .execute(&mut *conn)
                    .await?;
                    if resolved.is_none() {
                        resolved = Some((render, settings));
                    }
                }
                Err(reason) => {
                    sqlx::query(
                        "UPDATE contribution_images SET status = 'quarantined', status_reason = ?, rms_de = NULL,
                         native_sim = NULL, family = NULL, mono_filter = NULL, setting_source = '[]' WHERE id = ?",
                    )
                        .bind(reason)
                        .bind(image)
                        .execute(&mut *conn)
                        .await?;
                }
            }
        }
        let is_monochrome = resolved
            .as_ref()
            .is_some_and(|(render, _)| render.render_class == RenderClass::Monochrome);
        if is_monochrome && row.deferred_until.is_none() {
            defer_receipt(conn, &id, now).await?;
        } else if !is_monochrome && row.deferred_until.is_some() {
            sqlx::query("UPDATE contributions SET deferred_until = NULL WHERE id = ?")
                .bind(id.as_str())
                .execute(&mut *conn)
                .await?;
            sqlx::query("DELETE FROM deferred_expiries WHERE contribution_id = ?")
                .bind(id.as_str())
                .execute(&mut *conn)
                .await?;
        }
        if let Some((render, settings)) = resolved {
            let settings = serde_json::to_string(&settings).map_err(protocol)?;
            let previous_identity = crate::model_events::prepare_serial_link(
                conn,
                &credential,
                row.serial_hmac.as_deref(),
            )
            .await?;
            sqlx::query(
                "UPDATE contributions SET status = 'pending', serial_hmac = ?, settings = ?,
                     normalized_settings = ?, sim_key = ?, schema_snapshot_version = ?, render_class = ?
                 WHERE id = ?",
            )
            .bind(&row.serial_hmac)
            .bind(&settings)
            .bind(&settings)
            .bind(render.native_sim.as_str())
            .bind(version)
            .bind(store::render_class_str(render.render_class))
            .bind(id.as_str())
            .execute(&mut *conn)
            .await?;
            crate::model_events::finish_identity_link(conn, previous_identity, now).await?;
            if !is_monochrome && intent != IntentKind::Card {
                let epoch = record
                    .schema
                    .resolve_firmware(&row.firmware_version)
                    .ok_or_else(|| protocol("resolved contribution has no epoch"))?
                    .epoch;
                let realization = BodyRealizationId {
                    body,
                    epoch: ControlEpochId::new(epoch.id),
                    native_sim: render.native_sim,
                };
                crate::model_events::record_photo_fit_scope(
                    conn,
                    &id,
                    &realization,
                    (intent == IntentKind::Native).then_some(&render.family),
                    now,
                )
                .await?;
            }
            if let Some(provisional) =
                crate::admin::ProvisionalFirmware::of(&record.schema, &row.firmware_version)
            {
                crate::admin::note_provisional_firmware(conn, &provisional, now)
                    .await
                    .map_err(|_| protocol("the firmware range proposal could not be filed"))?;
            }
            if !is_monochrome {
                store::enqueue_consistency_score(conn, &id).await?;
            }
        } else {
            reset_receipt(
                conn,
                &id,
                &credential,
                row.serial_hmac.as_deref(),
                version,
                now,
            )
            .await?;
        }
        sqlx::query(
            "INSERT INTO unmapped_contributions (contribution_id, serial_hmac, checked_snapshot_version, waiting)
             VALUES (?, ?, ?, 0) ON CONFLICT(contribution_id) DO UPDATE SET waiting = 0, checked_snapshot_version = excluded.checked_snapshot_version",
        )
        .bind(id.as_str())
        .bind(row.serial_hmac)
        .bind(version)
        .execute(&mut *conn)
        .await?;
    }
    Ok(())
}

async fn restore_waiting(
    conn: &mut SqliteConnection,
    row: &WaitingContribution,
    version: i64,
    now: i64,
) -> Result<(), sqlx::Error> {
    let id = ContributionId::try_from(row.id.clone()).map_err(protocol)?;
    let credential = CredentialId::try_from(row.credential_id.clone()).map_err(protocol)?;
    crate::model_events::schema_receipt_reinterpreted(conn, &id, now).await?;
    reset_receipt(
        conn,
        &id,
        &credential,
        row.serial_hmac.as_deref(),
        version,
        now,
    )
    .await?;
    sqlx::query(
        "UPDATE contribution_images SET status = 'quarantined', status_reason = NULL, rms_de = NULL,
         native_sim = NULL, family = NULL, mono_filter = NULL, setting_source = '[]' WHERE contribution_id = ?",
    )
    .bind(id.as_str())
    .execute(&mut *conn)
    .await?;
    if row.deferred_until.is_none() {
        defer_receipt(conn, &id, now).await?;
    }
    sqlx::query(
        "INSERT INTO unmapped_contributions (contribution_id, serial_hmac, checked_snapshot_version, waiting)
         VALUES (?, ?, ?, 1) ON CONFLICT(contribution_id) DO UPDATE SET waiting = 1, checked_snapshot_version = excluded.checked_snapshot_version",
    )
    .bind(id.as_str())
    .bind(&row.serial_hmac)
    .bind(version)
    .execute(conn)
    .await?;
    Ok(())
}

async fn defer_receipt(
    conn: &mut SqliteConnection,
    id: &ContributionId,
    now: i64,
) -> Result<(), sqlx::Error> {
    let deadline = now + store::DEFERRED_RETENTION_SECONDS;
    sqlx::query("UPDATE contributions SET deferred_until = ? WHERE id = ?")
        .bind(deadline)
        .bind(id.as_str())
        .execute(&mut *conn)
        .await?;
    store::schedule_deferred_expiry(conn, id, deadline).await
}

async fn reset_receipt(
    conn: &mut SqliteConnection,
    id: &ContributionId,
    credential: &CredentialId,
    serial_hmac: Option<&[u8]>,
    version: i64,
    now: i64,
) -> Result<(), sqlx::Error> {
    let identity = crate::model_events::prepare_serial_link(conn, credential, serial_hmac).await?;
    sqlx::query(
        "UPDATE contributions SET status = 'quarantined', serial_hmac = NULL, settings = '[]',
         normalized_settings = '[]', sim_key = ?, schema_snapshot_version = ? WHERE id = ?",
    )
    .bind(looklab_schema::UNRESOLVED_SIM_WIRE)
    .bind(version)
    .bind(id.as_str())
    .execute(&mut *conn)
    .await?;
    crate::model_events::finish_identity_link(conn, identity, now).await?;
    Ok(())
}

fn protocol(error: impl core::fmt::Display) -> sqlx::Error {
    sqlx::Error::Protocol(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_upload::LookSettings;

    fn metadata(make: Option<&str>, software: Option<&str>, look: bool) -> ManifestMetadata {
        ManifestMetadata {
            make: make.map(str::to_owned),
            model: Some("X-T5".to_owned()),
            firmware: Some("2.10".to_owned()),
            lens_model: None,
            focal_length_mm: None,
            iso: None,
            shutter_seconds: None,
            aperture_f_number: None,
            exposure_compensation_ev: None,
            as_shot_wb: None,
            capture_month: None,
            software: software.map(str::to_owned),
            render_tag: None,
            render_tag_malformed: false,
            look: look.then(LookSettings::default),
        }
    }

    #[test]
    fn editor_software_wins_over_maker_notes() {
        let metadata = metadata(
            Some("Fujifilm"),
            Some("Adobe Photoshop Lightroom Classic 13.2 (Windows)"),
            true,
        );
        let disposition = Disposition::of(&metadata);
        assert_eq!(
            disposition,
            Disposition::Editor {
                app: EditorApp::Lightroom
            }
        );
        assert!(disposition.excluded());
        assert!(
            disposition
                .reason()
                .expect("reason")
                .starts_with("Exported from Adobe Lightroom.")
        );
    }

    #[test]
    fn camera_firmware_with_look_evidence_is_a_camera_render() {
        let disposition = Disposition::of(&metadata(
            Some("Fujifilm"),
            Some("Digital Camera X-T5 Ver2.10"),
            true,
        ));
        assert_eq!(disposition, Disposition::Camera);
        assert!(!disposition.excluded());
        assert!(disposition.reason().is_none());
    }

    #[test]
    fn fujifilm_without_look_evidence_is_re_saved() {
        let disposition = Disposition::of(&metadata(Some("Fujifilm"), Some("iOS 17.5.1"), false));
        assert_eq!(disposition, Disposition::Resaved);
        assert!(disposition.excluded());
        assert_eq!(
            disposition.reason().as_deref(),
            Some("This JPEG has no camera settings. Use the original from the memory card.")
        );
    }

    #[test]
    fn another_make_without_look_evidence_is_a_camera_render() {
        for make in ["Hasselblad", "OM System", "Sony", "Nikon"] {
            let disposition = Disposition::of(&metadata(
                Some(make),
                Some("Digital Camera X-T5 Ver2.10"),
                false,
            ));
            assert_eq!(disposition, Disposition::Camera, "{make}");
        }
    }

    #[test]
    fn an_unknown_make_without_look_evidence_is_a_camera_render() {
        let disposition =
            Disposition::of(&metadata(None, Some("Digital Camera X-T5 Ver2.10"), false));
        assert_eq!(disposition, Disposition::Camera);
    }

    #[test]
    fn an_editor_export_without_look_evidence_is_still_an_editor_export() {
        let disposition =
            Disposition::of(&metadata(Some("Fujifilm"), Some("darktable 4.6.1"), false));
        assert_eq!(
            disposition,
            Disposition::Editor {
                app: EditorApp::Darktable
            }
        );
    }

    #[test]
    fn an_editor_export_of_another_make_is_an_editor_export() {
        let disposition = Disposition::of(&metadata(
            Some("Hasselblad"),
            Some("Adobe Photoshop Lightroom Classic 13.2 (Windows)"),
            false,
        ));
        assert_eq!(
            disposition,
            Disposition::Editor {
                app: EditorApp::Lightroom
            }
        );
    }
}
