// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeSet;
use std::sync::Arc;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt as _;
use looklab_schema::BodyId;
use looklab_upload::{Challenge, Envelope, SimSelection, parse_envelope_strict, peek_nonce};
use serde::Serialize;
use tokio::task;

use crate::api::auth::SessionAuth;
use crate::blob::{BlobHash, BlobStore};
use crate::body_draft::{BodyDraft, DraftError};
use crate::body_schema::{
    BodyRecord, RenderClassProblem, RenderDeclaration, SettingsProblem, SnapshotVersionError,
    classify_renders, mono_filter_setting, validate_priority_settings, validate_settings,
    validate_stale_settings,
};
use crate::db::now_unix;
use crate::error::{ApiError, ApiResult, ErrorCode};
use crate::ids::{BlobAttemptId, ContributionId, CredentialId};
use crate::intake::Disposition;
use crate::preparse::{EnvelopeHeader, parse_header};
use crate::proposals::{self, PendingRegistration, ProposalError};
use crate::rate_limit::{Action, RateKey};
use crate::state::{AppState, BatchAdmissionError, PromotionError};
use crate::store::{
    self, ContributionKind, ContributionStatus, EstablishSend, ImageStatus, IntentKind,
    NewContribution, NewImage, NewSend, StoredSend,
};

const NONCE_END: usize = 40;

#[derive(Serialize)]
pub struct UploadResponse {
    contribution_id: ContributionId,
}

pub(super) fn snapshot_refresh_error(error: crate::state::StateError) -> ApiError {
    tracing::error!(%error, "camera settings snapshot refresh failed");
    ApiError::new(ErrorCode::Internal)
}

pub async fn body_draft(
    State(state): State<Arc<AppState>>,
    Path((make, model)): Path<(String, String)>,
) -> ApiResult<Json<String>> {
    let id =
        BodyId::new(&format!("{make}/{model}")).map_err(|_| ApiError::new(ErrorCode::NotFound))?;
    state
        .refresh_body_snapshot()
        .await
        .map_err(snapshot_refresh_error)?;
    let bodies = state.bodies.read().await;
    if let Some(body) = bodies.get(&id) {
        return Ok(Json(body.schema.source().to_owned()));
    }
    drop(bodies);
    if !looklab_meta::make_has_look_fields(Some(id.make())) {
        return Err(ApiError::new(ErrorCode::NotFound));
    }
    let schema = draft(&state, &id, id.make(), id.model())?.schema;
    Ok(Json(schema))
}

fn draft(state: &AppState, id: &BodyId, make: &str, model: &str) -> ApiResult<BodyDraft> {
    let result = state.manuals.camera(id).map(crate::body_draft::derive);
    match result {
        Some(Ok(draft)) => Ok(draft),
        Some(Err(error @ DraftError::Decoder(_))) => Err(draft_error(error)),
        Some(Err(error @ (DraftError::Document(_) | DraftError::Yaml(_)))) => {
            Err(draft_error(error))
        }
        None | Some(Err(DraftError::Missing(..))) => {
            crate::body_draft::unmapped(id, make, model).map_err(draft_error)
        }
    }
}

fn draft_error(error: DraftError) -> ApiError {
    tracing::error!(%error, "body draft failed");
    ApiError::new(ErrorCode::Internal)
}

fn registration_error(error: ProposalError) -> ApiError {
    tracing::error!(%error, "body registration failed");
    ApiError::new(ErrorCode::Internal)
}

pub async fn upload(
    State(state): State<Arc<AppState>>,
    session: Result<SessionAuth, ApiError>,
    request: Request,
) -> ApiResult<Response> {
    let _slot = state
        .upload_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| ApiError::new(ErrorCode::Busy))?;
    let content_type = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok());
    if content_type != Some("application/octet-stream") {
        return Err(ApiError::new(ErrorCode::UnsupportedMediaType));
    }
    declared_length(request.headers(), state.config.limits.max_body_bytes)?;

    let mut body = request.into_body();
    let max_bytes = state.config.limits.max_body_bytes;
    let read = async {
        let mut bytes = Vec::new();
        read_until(&mut body, &mut bytes, NONCE_END, max_bytes).await?;
        if bytes.len() < NONCE_END {
            return Err(ApiError::new(ErrorCode::MalformedEnvelope));
        }
        peek_nonce(&bytes).map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
        read_rest(&mut body, &mut bytes, max_bytes).await?;
        Ok::<Bytes, ApiError>(Bytes::from(bytes))
    };
    let body = tokio::time::timeout(state.config.body_timeout, read)
        .await
        .map_err(|_| ApiError::new(ErrorCode::RequestTimeout))??;

    let header = parse_header(&body, &state.config.limits).map_err(|error| match error {
        crate::preparse::HeaderError::UnsupportedVersion(_) => {
            ApiError::with_action(ErrorCode::EnvelopeVersionUnsupported, "reload_and_prepare")
        }
        _ => ApiError::new(ErrorCode::MalformedEnvelope),
    })?;
    let session = session?;
    state
        .rate_limiter
        .check_with_retry(&RateKey::GlobalUpload)
        .map_err(|wait| ApiError::upload_rate_limit("UPLOAD_GLOBAL_LIMIT", wait))?;

    let challenge = Challenge::for_send(&header.nonce, &header.send_manifest_hash);
    let actor = session
        .authorize_without_touch(challenge.as_bytes(), &header.session_signature)
        .await?;
    let credential = actor.credential().clone();
    if store::intake_blocked(&state.db, &credential)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?
    {
        return Err(ApiError::new(ErrorCode::CredentialBlocked));
    }
    let standing = store::credential_standing(&state.db, &credential)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?
        .ok_or_else(|| ApiError::new(ErrorCode::CredentialUnknown))?;
    let send = store::find_send(&state.db, &header.nonce)
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let mut send_expires_at = send.as_ref().map(|send| send.expires_at);
    match send {
        Some(send) => {
            check_send_binding(&send, header.send_manifest_hash.as_bytes(), &credential)?;
            check_send_open(&send)?;
            check_batch_pending(&state, &header).await?;
        }
        None => {
            let batch_hashes = header
                .send_manifest
                .batches
                .iter()
                .map(|hash| *hash.as_bytes())
                .collect::<Vec<_>>();
            let attestation_hashes = header
                .send_manifest
                .attestations
                .iter()
                .map(|hash| *hash.as_bytes())
                .collect::<Vec<_>>();
            let new_send = NewSend {
                manifest_hash: header.send_manifest_hash.as_bytes(),
                nonce: &header.nonce,
                credential_id: credential.as_str().as_bytes(),
                token_hash: session.token_hash().as_bytes(),
                batch_hashes: &batch_hashes,
                attestation_hashes: &attestation_hashes,
            };
            match store::establish_send(&state.db, &new_send)
                .await
                .map_err(|_| ApiError::new(ErrorCode::Internal))?
            {
                EstablishSend::Established => {
                    send_expires_at = Some(
                        store::find_send(&state.db, &header.nonce)
                            .await
                            .map_err(|_| ApiError::new(ErrorCode::Internal))?
                            .ok_or_else(|| ApiError::new(ErrorCode::Internal))?
                            .expires_at,
                    );
                }
                EstablishSend::Existing(send) => {
                    send_expires_at = Some(send.expires_at);
                    check_send_binding(&send, header.send_manifest_hash.as_bytes(), &credential)?;
                    check_send_open(&send)?;
                    check_batch_pending(&state, &header).await?;
                }
                EstablishSend::Unknown => {
                    return Err(ApiError::new(ErrorCode::NonceUnknown));
                }
                EstablishSend::Expired => {
                    return Err(ApiError::new(ErrorCode::NonceExpired));
                }
                EstablishSend::Replayed => {
                    return Err(ApiError::new(ErrorCode::NonceReplayed));
                }
            }
        }
    }
    state
        .rate_limiter
        .check_with_retry(&RateKey::Action {
            action: Action::Upload,
            credential: credential.clone(),
        })
        .map_err(|wait| ApiError::upload_rate_limit("UPLOAD_CREDENTIAL_LIMIT", wait))?;
    session.touch().await;

    let send_expires_at = send_expires_at.ok_or_else(|| ApiError::new(ErrorCode::Internal))?;
    let attempt = state
        .batch_admission
        .try_begin(
            header.nonce.as_bytes(),
            header.manifest_hash.as_bytes(),
            send_expires_at,
        )
        .map_err(|error| match error {
            BatchAdmissionError::InFlight => ApiError::new(ErrorCode::Busy),
            BatchAdmissionError::Exhausted => ApiError::new(ErrorCode::BatchAttemptsExhausted),
            BatchAdmissionError::Capacity => ApiError::new(ErrorCode::Busy),
        })?;

    let params = state.trust.pow_params(standing);
    let n_images = header.n_images();
    let pow_json = serde_json::to_string(header.pow.as_array())
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let pow_challenge = header.pow_challenge();
    let pow = header.pow;
    task::spawn_blocking(move || looklab_upload::verify(&pow_challenge, n_images, &params, &pow))
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?
        .map_err(|_| ApiError::new(ErrorCode::PowInvalid))?;

    let limits = state.config.limits;
    let body_for_parse = body.clone();
    let (mut envelope, counts) =
        task::spawn_blocking(move || -> Result<(Envelope, Vec<i64>), ApiError> {
            let envelope =
                parse_envelope_strict(&body_for_parse, &limits).map_err(|error| match error {
                    looklab_upload::EnvelopeError::UnsupportedVersion(_) => ApiError::with_action(
                        ErrorCode::EnvelopeVersionUnsupported,
                        "reload_and_prepare",
                    ),
                    _ => ApiError::new(ErrorCode::MalformedEnvelope),
                })?;
            let counts = blob_counts(&envelope)?;
            Ok((envelope, counts))
        })
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))??;

    if envelope.nonce != header.nonce
        || envelope.send_manifest_hash != header.send_manifest_hash
        || envelope.manifest_hash() != header.manifest_hash
    {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }

    let snapshot_guard = proposals::SnapshotGuard::acquire().await;
    state
        .refresh_body_snapshot()
        .await
        .map_err(snapshot_refresh_error)?;
    let id = &envelope.manifest.body;
    let selection = SimSelection::from_wire(&envelope.manifest.sim_key);
    let awaiting_settings = selection == SimSelection::Unresolved;
    let priority = envelope.pending_mode.is_some();
    if priority && awaiting_settings {
        return Err(ApiError::new(ErrorCode::SchemaInvalid));
    }
    let reported_identity = envelope
        .manifest
        .images
        .first()
        .and_then(|image| image.meta.make.as_deref().zip(image.meta.model.as_deref()));
    if awaiting_settings
        && (!looklab_meta::make_has_look_fields(Some(id.make()))
            || !envelope.manifest.images.iter().all(|image| {
                image
                    .meta
                    .make
                    .as_deref()
                    .zip(image.meta.model.as_deref())
                    .is_some_and(|(make, model)| {
                        looklab_schema::body_id_from_name(make, model).as_ref() == Ok(id)
                    })
            }))
    {
        return Err(ApiError::new(ErrorCode::BodyUnknown));
    }
    if awaiting_settings {
        let manifest = &envelope.manifest;
        if !manifest.settings.is_empty()
            || manifest.images.iter().any(|image| {
                image.meta.firmware_for_unmapped() != manifest.firmware_version.as_str()
            })
        {
            return Err(ApiError::new(ErrorCode::SchemaInvalid));
        }
    }
    let mut version = envelope.manifest.community_snapshot_version;
    let mut bodies = Some(state.bodies.read().await);
    let mut active_version = bodies
        .as_ref()
        .expect("snapshot read guard")
        .current_version();
    let known = bodies
        .as_ref()
        .expect("snapshot read guard")
        .at(version)
        .map_err(|error| match error {
            SnapshotVersionError::Unknown { .. } => ApiError::new(ErrorCode::SnapshotUnknown),
            SnapshotVersionError::TooOld { .. } => ApiError::new(ErrorCode::SnapshotTooOld),
        })?
        .contains_key(id.as_str());
    let mut registration_draft = None;
    let derived = if known {
        None
    } else {
        if priority {
            return Err(ApiError::new(ErrorCode::BodyUnknown));
        }
        drop(bodies.take());
        if !looklab_meta::make_has_look_fields(Some(id.make()))
            || (state.manuals.camera(id).is_none() && !awaiting_settings)
        {
            return Err(ApiError::new(ErrorCode::BodyUnknown));
        }
        snapshot_guard
            .settle_pending(&state)
            .await
            .map_err(registration_error)?;
        state
            .refresh_body_snapshot()
            .await
            .map_err(snapshot_refresh_error)?;
        active_version = state.bodies.read().await.current_version();
        let existing = proposals::registration_version(&state.db, id)
            .await
            .map_err(registration_error)?;
        if let Some(registered) = existing {
            version = if awaiting_settings {
                registered
            } else {
                let current = state.bodies.read().await;
                current
                    .get(id)
                    .map_or(registered, |_| current.current_version())
            };
            bodies = Some(state.bodies.read().await);
            None
        } else {
            let (make, model) = if let Some(camera) = state.manuals.camera(id) {
                (camera.make.as_str(), camera.model.as_str())
            } else {
                reported_identity.ok_or_else(|| ApiError::new(ErrorCode::BodyUnknown))?
            };
            let draft = draft(&state, id, make, model)?;
            let record = BodyRecord {
                make: make.to_owned(),
                model: model.to_owned(),
                exif_aliases: Vec::new(),
                schema: looklab_schema::validate_control_schema(&draft.schema)
                    .map_err(|_| ApiError::new(ErrorCode::Internal))?,
            };
            registration_draft = Some(draft);
            Some(record)
        }
    };
    let body_record = match &derived {
        Some(record) => record,
        None => bodies
            .as_ref()
            .and_then(|bodies| bodies.at(version).ok())
            .and_then(|records| records.get(id.as_str()))
            .ok_or_else(|| ApiError::new(ErrorCode::Internal))?,
    };
    if awaiting_settings != body_record.schema.needs_mapping() {
        return Err(ApiError::new(ErrorCode::SchemaInvalid));
    }
    if priority
        && (!id.make().eq_ignore_ascii_case("fujifilm")
            || !envelope.manifest.images.iter().all(|image| {
                Disposition::of(&image.meta) == Disposition::Camera
                    && image
                        .meta
                        .make
                        .as_deref()
                        .zip(image.meta.model.as_deref())
                        .is_some_and(|(make, model)| {
                            make.trim().eq_ignore_ascii_case(&body_record.make)
                                && (model.trim().eq_ignore_ascii_case(&body_record.model)
                                    || body_record
                                        .exif_aliases
                                        .iter()
                                        .any(|alias| model.trim().eq_ignore_ascii_case(alias)))
                        })
            }))
    {
        return Err(ApiError::new(ErrorCode::BodyUnknown));
    }
    if known && !awaiting_settings && version != active_version {
        let active = bodies
            .as_ref()
            .expect("snapshot read guard")
            .get(id)
            .ok_or_else(|| ApiError::with_action(ErrorCode::SchemaInvalid, "reload_and_prepare"))?;
        validate_stale_settings(
            body_record,
            active,
            envelope.manifest.firmware_version.as_str(),
            &envelope.manifest.settings,
        )
        .map_err(|_| ApiError::with_action(ErrorCode::SchemaInvalid, "reload_and_prepare"))?;
    }
    let card = matches!(envelope.manifest.intent, looklab_upload::Intent::Card(_));
    let card_family = match &envelope.manifest.intent {
        looklab_upload::Intent::Card(looklab_upload::CardDeclaration::Tagged(tag)) => {
            looklab_schema::LookId::new(tag.look_slug.as_str()).ok()
        }
        _ => None,
    };
    let dispositions = envelope
        .manifest
        .images
        .iter()
        .map(|image| (!awaiting_settings).then(|| Disposition::of(&image.meta)))
        .collect::<Vec<_>>();
    let camera_images = dispositions
        .iter()
        .filter(|disposition| **disposition == Some(Disposition::Camera))
        .count();
    if registration_draft.is_some()
        && !awaiting_settings
        && (camera_images == 0
            || envelope
                .manifest
                .images
                .iter()
                .zip(&dispositions)
                .any(|(image, disposition)| {
                    *disposition == Some(Disposition::Camera)
                        && !image
                            .meta
                            .make
                            .as_deref()
                            .zip(image.meta.model.as_deref())
                            .is_some_and(|(make, model)| {
                                make.trim().eq_ignore_ascii_case(&body_record.make)
                                    && model.trim().eq_ignore_ascii_case(&body_record.model)
                            })
                }))
    {
        return Err(ApiError::new(ErrorCode::BodyUnknown));
    }
    if priority {
        let epoch = body_record
            .schema
            .resolve_firmware(envelope.manifest.firmware_version.as_str())
            .ok_or_else(|| ApiError::new(ErrorCode::SchemaInvalid))?
            .epoch;
        for image in &envelope.manifest.images {
            let actual = looklab_schema::classify_render(
                epoch,
                &looklab_schema::MakernoteValues::from(&image.meta),
            )
            .map_err(|_| ApiError::new(ErrorCode::SchemaInvalid))?;
            let SimSelection::Resolved(sim) = selection else {
                return Err(ApiError::new(ErrorCode::SchemaInvalid));
            };
            let mono = actual.render_class == looklab_schema::RenderClass::Monochrome;
            if actual.native_sim != *sim
                || mono
                    != (envelope.manifest.render_class == looklab_upload::RenderClass::Monochrome)
            {
                return Err(ApiError::new(ErrorCode::SchemaInvalid));
            }
        }
    }
    let classified = if camera_images == 0 {
        Vec::new()
    } else if let SimSelection::Resolved(sim_key) = selection {
        classify_renders(
            body_record,
            RenderDeclaration {
                firmware: envelope.manifest.firmware_version.as_str(),
                sim_key,
                signed_class: envelope.manifest.render_class,
                card,
                card_family: card_family.as_ref(),
                setting_filter: mono_filter_setting(
                    body_record,
                    envelope.manifest.firmware_version.as_str(),
                    &envelope.manifest.settings,
                ),
            },
            envelope
                .manifest
                .images
                .iter()
                .zip(&dispositions)
                .filter(|(_, disposition)| **disposition == Some(Disposition::Camera))
                .map(|(image, _)| &image.meta),
        )
        .map_err(render_class_error)?
    } else {
        return Err(ApiError::new(ErrorCode::Internal));
    };
    if let SimSelection::Resolved(sim_key) = selection
        && camera_images > 0
    {
        let validate = if priority {
            validate_priority_settings
        } else {
            validate_settings
        };
        validate(
            body_record,
            envelope.manifest.firmware_version.as_str(),
            sim_key,
            card_family.as_ref(),
            &envelope.manifest.settings,
            card,
            envelope.manifest.render_class == looklab_upload::RenderClass::Monochrome,
        )
        .map_err(settings_error)?;
    }

    let model_scope = if !priority
        && camera_images > 0
        && envelope.manifest.render_class == looklab_upload::RenderClass::Colour
        && !card
    {
        let epoch = body_record
            .schema
            .resolve_firmware(envelope.manifest.firmware_version.as_str())
            .ok_or_else(|| ApiError::new(ErrorCode::Internal))?
            .epoch;
        let classified = classified
            .first()
            .ok_or_else(|| ApiError::new(ErrorCode::MalformedEnvelope))?;
        Some(ModelEvidenceScope {
            realization: looklab_schema::BodyRealizationId {
                body: body_record.schema.body.clone(),
                epoch: looklab_schema::ControlEpochId::new(epoch.id),
                native_sim: classified.native_sim.clone(),
            },
            native_family: matches!(envelope.manifest.intent, looklab_upload::Intent::Native)
                .then(|| classified.family.clone()),
        })
    } else {
        None
    };

    let serial_hmac = match envelope.serial.take().filter(|_| !priority) {
        Some(serial) => {
            let hmac = serial.hmac(
                &state.secret.hmac_key(),
                &body_record.make,
                &body_record.model,
            );
            Some(*hmac.as_bytes())
        }
        None => None,
    };
    let provisional = (!awaiting_settings)
        .then(|| {
            crate::admin::ProvisionalFirmware::of(
                &body_record.schema,
                envelope.manifest.firmware_version.as_str(),
            )
        })
        .flatten();
    drop(bodies);
    let registration = match registration_draft {
        Some(draft) => {
            let pending = PendingRegistration::prepare(&state, id, draft)
                .await
                .map_err(registration_error)?;
            version = pending.version();
            Some(pending)
        }
        None => None,
    };

    let waiting_body = awaiting_settings.then(|| id.clone());
    let Envelope {
        manifest,
        blobs,
        pending_mode,
        ..
    } = envelope;

    let setting_source = serde_json::to_string(
        &manifest
            .settings
            .entries()
            .iter()
            .map(|entry| (entry.key.clone(), entry.source))
            .collect::<Vec<_>>(),
    )
    .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let mut classified = classified.into_iter();
    let images = manifest
        .images
        .iter()
        .zip(counts)
        .zip(dispositions)
        .enumerate()
        .map(
            |(index, ((image, n_samples), disposition))| -> ApiResult<NewImage> {
                let excluded = disposition.is_none_or(Disposition::excluded);
                let classification = if excluded {
                    None
                } else {
                    Some(
                        classified
                            .next()
                            .ok_or_else(|| ApiError::new(ErrorCode::MalformedEnvelope))?,
                    )
                };
                let (meta_json, priority_reason) = match &pending_mode {
                    Some(looklab_upload::PendingMode::DynamicRangePriority(evidence)) => {
                        let raw = evidence[index];
                        let mut meta = serde_json::to_value(&image.meta)
                            .map_err(|_| ApiError::new(ErrorCode::Internal))?;
                        meta["dynamic_range_priority"] = serde_json::to_value(raw)
                            .map_err(|_| ApiError::new(ErrorCode::Internal))?;
                        (meta.to_string(), Some(priority_status_reason(raw)))
                    }
                    None => (
                        serde_json::to_string(&image.meta)
                            .map_err(|_| ApiError::new(ErrorCode::Internal))?,
                        None,
                    ),
                };
                Ok(NewImage {
                    samples_hash: image.blob_sha256,
                    n_samples,
                    meta_json,
                    rerender_group: image.rerender_group.map(|group| hex(group.as_bytes())),
                    setting_source: setting_source.clone(),
                    render_class: classification
                        .as_ref()
                        .map_or(manifest.render_class, |classified| classified.render_class),
                    native_sim: classification
                        .as_ref()
                        .map(|classified| classified.native_sim.clone()),
                    family: classification
                        .as_ref()
                        .map(|classified| classified.family.clone()),
                    mono_filter: classification.and_then(|classified| classified.mono_filter),
                    status: if excluded || priority {
                        ImageStatus::Quarantined
                    } else {
                        ImageStatus::Pending
                    },
                    status_reason: priority_reason
                        .or_else(|| disposition.and_then(Disposition::reason)),
                })
            },
        )
        .collect::<ApiResult<Vec<_>>>()?;
    let status = if priority || camera_images == 0 {
        ContributionStatus::Quarantined
    } else {
        ContributionStatus::Pending
    };

    let (intent, target_look, card) = match &manifest.intent {
        looklab_upload::Intent::Native => (IntentKind::Native, None, None),
        looklab_upload::Intent::Recipe { target_look } => (
            IntentKind::Recipe,
            Some(target_look.as_str().to_owned()),
            None,
        ),
        looklab_upload::Intent::Card(declaration) => {
            let card = serde_json::to_string(declaration)
                .map_err(|_| ApiError::new(ErrorCode::Internal))?;
            (IntentKind::Card, None, Some(card))
        }
    };

    let deferred_until = (priority
        || awaiting_settings
        || manifest.render_class == looklab_upload::RenderClass::Monochrome)
        .then(|| now_unix() + store::DEFERRED_RETENTION_SECONDS);
    let contribution_id = ContributionId::new();
    let staged = StagedUpload::new(
        images.iter().map(|image| image.samples_hash).collect(),
        blobs,
        state.blobs.clone(),
    );
    store::stage_blobs(
        &state.db,
        &staged.attempt,
        &staged.hashes,
        staged.expires_at,
    )
    .await?;
    let completion = complete(
        &state,
        NewContribution {
            id: contribution_id.clone(),
            credential_id: credential.clone(),
            manifest_hash: *header.manifest_hash.as_bytes(),
            send_nonce: header.nonce,
            session_token_hash: *session.token_hash().as_bytes(),
            pow: pow_json,
            kind: ContributionKind::from_upload(manifest.kind),
            serial_hmac,
            intent,
            target_look,
            card,
            body_id: manifest.body.as_str().to_owned(),
            firmware_version: manifest.firmware_version.as_str().to_owned(),
            sim_key: manifest.sim_key.as_str().to_owned(),
            settings_json: serde_json::to_string(&manifest.settings)
                .map_err(|_| ApiError::new(ErrorCode::Internal))?,
            normalized_settings: manifest.settings.clone(),
            community_snapshot_version: manifest.community_snapshot_version,
            schema_snapshot_version: (version != manifest.community_snapshot_version)
                .then_some(version),
            render_class: manifest.render_class,
            monochrome_authorization: manifest.monochrome_authorization,
            deferred_until,
            status,
            images,
        },
        &staged,
        model_scope,
        registration.as_ref(),
        IntakeCommit {
            awaiting_settings,
            priority,
            active_version,
            provisional,
        },
    )
    .await;
    if let Err(error) = completion {
        let _ = store::discard_staged(
            &state.db,
            state.blobs.as_ref(),
            &staged.attempt,
            &staged.hashes,
        )
        .await;
        return Err(error);
    }
    attempt.succeed();
    if let Some(registration) = registration
        && let Err(error) = registration.publish(&state).await
    {
        tracing::error!(%error, "body snapshot publication remains pending");
    }
    drop(snapshot_guard);
    if let Some(body) = waiting_body.as_ref() {
        let bodies = state.bodies.read().await;
        if let Err(error) = crate::intake::resolve_waiting(&state.db, &bodies, Some(body)).await {
            tracing::error!(%error, "waiting camera settings resolution failed");
        }
    }

    Ok((
        StatusCode::CREATED,
        Json(UploadResponse { contribution_id }),
    )
        .into_response())
}

fn priority_status_reason(raw: looklab_upload::DrPriorityEvidence) -> String {
    let detail = match (raw.selector, raw.auto_strength, raw.fixed_strength) {
        (Some(1 | 2), None, None) => "strength not recorded",
        (Some(1 | 2), Some(1 | 2), None) | (Some(1 | 2), None, Some(1 | 2)) => {
            "raw selector and strength retained"
        }
        _ => "conflicting or unrecognized raw priority tags retained",
    };
    format!("Dynamic Range Priority ({detail}) recorded, not yet used in fitting or matching.")
}

pub(crate) fn check_send_binding(
    send: &StoredSend,
    manifest_hash: &[u8; 32],
    credential: &CredentialId,
) -> ApiResult<()> {
    if send.manifest_hash != *manifest_hash {
        return Err(ApiError::new(ErrorCode::SendManifestInvalid));
    }
    if send.credential_id != credential.as_str().as_bytes() {
        return Err(ApiError::new(ErrorCode::SendCredentialMismatch));
    }
    Ok(())
}

pub(crate) fn check_send_open(send: &StoredSend) -> ApiResult<()> {
    if send.completed_at.is_some() || send.withdrawn_at.is_some() {
        return Err(ApiError::new(ErrorCode::SendReplayed));
    }
    if now_unix() > send.expires_at {
        return Err(ApiError::new(ErrorCode::SendExpired));
    }
    Ok(())
}

async fn check_batch_pending(state: &AppState, header: &EnvelopeHeader) -> ApiResult<()> {
    match store::find_send_batch(&state.db, &header.nonce, header.manifest_hash.as_bytes())
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?
    {
        None => Err(ApiError::new(ErrorCode::SendManifestInvalid)),
        Some(Some(_)) => Err(ApiError::new(ErrorCode::BatchReplayed)),
        Some(None) => Ok(()),
    }
}

struct ModelEvidenceScope {
    realization: looklab_schema::BodyRealizationId,
    native_family: Option<looklab_schema::LookId>,
}

struct IntakeCommit {
    awaiting_settings: bool,
    priority: bool,
    active_version: looklab_upload::CommunitySnapshotVersion,
    /// A firmware version outside every declared range: files or widens the range proposal.
    provisional: Option<crate::admin::ProvisionalFirmware>,
}

async fn complete(
    state: &AppState,
    mut contribution: NewContribution,
    staged: &StagedUpload,
    model_scope: Option<ModelEvidenceScope>,
    registration: Option<&PendingRegistration>,
    admission: IntakeCommit,
) -> ApiResult<()> {
    let IntakeCommit {
        awaiting_settings,
        priority,
        active_version,
        provisional,
    } = admission;
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    // An approved but not yet activated snapshot may have checked that
    // retained settings are safe to reinterpret. Do not admit more receipts
    // until that change activates. Publication bookkeeping for an already
    // activated or superseded snapshot cannot change the active authority.
    let (current, pending): (i64, bool) = sqlx::query_as(
        "SELECT COALESCE(active.version, 0),
                EXISTS(SELECT 1 FROM proposals p WHERE p.publication = 'pending'
                  AND (p.published_version IS NULL
                    OR p.published_version > COALESCE(active.version, 0)
                    OR (p.published_version = active.version
                      AND p.published_hash IS NOT active.content_hash)))
         FROM (SELECT 1) LEFT JOIN community_snapshot_activation active ON active.id = 1",
    )
    .fetch_one(&mut *tx)
    .await?;
    if u64::try_from(current).ok() != Some(active_version.get()) || pending {
        return Err(ApiError::with_action(
            ErrorCode::SchemaInvalid,
            "reload_and_prepare",
        ));
    }
    let mut tx = staged.acquire(tx).await?;
    if store::intake_blocked_conn(&mut tx, &contribution.credential_id)
        .await
        .map_err(database_error)?
    {
        return Err(ApiError::new(ErrorCode::CredentialBlocked));
    }
    let body =
        BodyId::new(&contribution.body_id).map_err(|_| ApiError::new(ErrorCode::Internal))?;
    let rejected = proposals::rejected_body_proposal(&mut tx, &body)
        .await
        .map_err(registration_error)?;
    if rejected.is_some() {
        contribution.serial_hmac = None;
    }
    let held_serial = if awaiting_settings {
        contribution.serial_hmac.take()
    } else {
        None
    };
    store::insert_contribution(&mut tx, &contribution).await?;
    if awaiting_settings {
        sqlx::query(
            "INSERT INTO unmapped_contributions (contribution_id, serial_hmac, checked_snapshot_version)
             VALUES (?, ?, ?)",
        )
        .bind(contribution.id.as_str())
        .bind(held_serial.as_ref().map(|hmac| hmac.as_slice()))
        .bind(i64::try_from(contribution.schema_snapshot_version
            .unwrap_or(contribution.community_snapshot_version).get()).unwrap_or(i64::MAX))
        .execute(&mut *tx)
        .await?;
    }
    if let Some(registration) = registration {
        registration
            .record(&mut tx, Some(&contribution.id))
            .await
            .map_err(registration_error)?;
    }
    if let Some(proposal) = &rejected
        && !priority
    {
        proposals::reject_body_evidence(&mut tx, &body, proposal, Some(&contribution.id))
            .await
            .map_err(registration_error)?;
    }
    if rejected.is_none()
        && let Some(scope) = model_scope
    {
        crate::model_events::record_photo_fit_scope(
            &mut tx,
            &contribution.id,
            &scope.realization,
            scope.native_family.as_ref(),
            now_unix(),
        )
        .await
        .map_err(database_error)?;
    }
    if rejected.is_none()
        && let Some(provisional) = &provisional
    {
        crate::admin::note_provisional_firmware(&mut tx, provisional, now_unix())
            .await
            .map_err(|_| ApiError::new(ErrorCode::Internal))?;
    }
    if !priority
        && !awaiting_settings
        && rejected.is_none()
        && let Some(camera) = state.manuals.camera(&body)
    {
        let summary = crate::manual_confirm::summary_with(&mut tx, camera)
            .await
            .map_err(database_error)?;
        crate::manual_confirm::promotion_audit_with(&mut tx, camera, &summary)
            .await
            .map_err(database_error)?;
    }
    if let Some(hmac) = contribution.serial_hmac {
        let linked: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT credential_id) FROM contributions WHERE serial_hmac = ?",
        )
        .bind(hmac.to_vec())
        .fetch_one(&mut *tx)
        .await?;
        if linked > 1 {
            store::request_publication(&mut tx).await?;
        }
    }
    if !store::mark_send_batch_received(
        &mut tx,
        &contribution.send_nonce,
        &contribution.manifest_hash,
        &contribution.id,
    )
    .await?
    {
        return Err(ApiError::new(ErrorCode::BatchReplayed));
    }
    store::increment_send_received(&mut tx, &contribution.send_nonce).await?;
    if rejected.is_none()
        && registration.is_none()
        && contribution.status == ContributionStatus::Pending
        && contribution.render_class == looklab_upload::RenderClass::Colour
    {
        store::enqueue_consistency_score(&mut tx, &contribution.id).await?;
    }
    store::clear_staged(&mut tx, &staged.attempt).await?;
    tx.commit().await.map_err(database_error)?;
    Ok(())
}

pub(super) fn promotion_error(error: PromotionError) -> ApiError {
    match error {
        PromotionError::Stale => ApiError::new(ErrorCode::SignatureInvalid),
        PromotionError::Busy => ApiError::new(ErrorCode::Busy),
    }
}

fn blob_counts(envelope: &Envelope) -> Result<Vec<i64>, ApiError> {
    let mut counts = Vec::with_capacity(envelope.blobs.len());
    for (blob, image) in envelope.blobs.iter().zip(envelope.manifest.images.iter()) {
        let hash = BlobHash::of(blob);
        if hash.as_bytes() != &image.blob_sha256 {
            return Err(ApiError::new(ErrorCode::MalformedEnvelope));
        }
        let n = match image.blob_kind {
            looklab_upload::BlobKind::Samples => looklab_samples::decode(blob)
                .map_err(|_| ApiError::new(ErrorCode::Internal))?
                .n(),
            looklab_upload::BlobKind::PatchTable => looklab_samples::decode_patch_table(blob)
                .map_err(|_| ApiError::new(ErrorCode::Internal))?
                .rows()
                .len(),
        };
        counts.push(i64::try_from(n).unwrap_or(i64::MAX));
    }
    Ok(counts)
}

/// One upload's blob reservation and bytes.
struct StagedUpload {
    attempt: BlobAttemptId,
    hashes: Vec<[u8; 32]>,
    blobs: Arc<Vec<Vec<u8>>>,
    store: Arc<dyn BlobStore>,
    expires_at: i64,
}

impl StagedUpload {
    fn new(hashes: Vec<[u8; 32]>, blobs: Vec<Vec<u8>>, store: Arc<dyn BlobStore>) -> Self {
        Self {
            attempt: BlobAttemptId::new(),
            hashes,
            blobs: Arc::new(blobs),
            store,
            expires_at: now_unix() + store::STAGED_TTL_SECONDS,
        }
    }

    /// Verifies the reservation and writes under a transaction the blocking task owns.
    async fn acquire(
        &self,
        mut tx: sqlx::Transaction<'static, sqlx::Sqlite>,
    ) -> ApiResult<sqlx::Transaction<'static, sqlx::Sqlite>> {
        if !store::reservation_live(&mut tx, &self.attempt, self.distinct_hashes()).await? {
            return Err(ApiError::new(ErrorCode::Busy));
        }
        let store = self.store.clone();
        let hashes = self.hashes.clone();
        let blobs = self.blobs.clone();
        let (tx, ()) = crate::blob::write_guarded(tx, move || {
            for (hash, blob) in hashes.iter().zip(blobs.iter()) {
                if let Err(error) = store.put(BlobHash::from_bytes(*hash), blob) {
                    return ((), Err(error));
                }
            }
            ((), Ok(()))
        })
        .await
        .map_err(|_| ApiError::new(ErrorCode::Internal))?;
        Ok(tx)
    }

    fn distinct_hashes(&self) -> usize {
        self.hashes.iter().collect::<BTreeSet<_>>().len()
    }
}

fn settings_error(problem: SettingsProblem) -> ApiError {
    use looklab_upload::SettingsSourceError;

    let reason = match problem {
        SettingsProblem::NoEpoch => "NO_FIRMWARE_EPOCH",
        SettingsProblem::UnknownSim(_) => "UNKNOWN_SIMULATION",
        SettingsProblem::UnknownControl(_) => "UNKNOWN_CONTROL",
        SettingsProblem::StepOutOfRange(_) => "SETTING_OUT_OF_RANGE",
        SettingsProblem::SpatialNotTolerated(_) => "SPATIAL_NOT_TOLERATED",
        SettingsProblem::Source(SettingsSourceError::MissingLookAffectingControl { .. }) => {
            "MISSING_SETTING"
        }
        SettingsProblem::Source(SettingsSourceError::ReproducedWithoutMapping { .. }) => {
            "SETTING_WITHOUT_MAPPING"
        }
        SettingsProblem::ChangedPhysicalValue(_) => "CHANGED_PHYSICAL_VALUE",
        SettingsProblem::PriorityOverride(_) => "PRIORITY_OVERRIDE",
    };
    ApiError::with_reason(ErrorCode::SchemaInvalid, reason)
}

fn render_class_error(problem: RenderClassProblem) -> ApiError {
    match problem {
        RenderClassProblem::ClassMismatch { .. }
        | RenderClassProblem::SimMismatch { .. }
        | RenderClassProblem::AmbiguousSim
        | RenderClassProblem::CardFamilyUnknown
        | RenderClassProblem::MonochromeUnsupported { .. } => {
            ApiError::new(ErrorCode::RenderClassMismatch)
        }
        RenderClassProblem::Mapping(looklab_schema::MappingError::RenderClassConflict {
            ..
        }) => ApiError::new(ErrorCode::RenderClassMismatch),
        RenderClassProblem::NoEpoch => {
            ApiError::with_reason(ErrorCode::SchemaInvalid, "NO_FIRMWARE_EPOCH")
        }
        RenderClassProblem::UnknownSim(_) => {
            ApiError::with_reason(ErrorCode::SchemaInvalid, "UNKNOWN_SIMULATION")
        }
        RenderClassProblem::Mapping(_) => {
            ApiError::with_reason(ErrorCode::SchemaInvalid, "RENDER_MAPPING_INVALID")
        }
    }
}

pub(super) fn database_error(error: sqlx::Error) -> ApiError {
    if matches!(&error, sqlx::Error::Database(detail) if detail.is_unique_violation()) {
        return ApiError::new(ErrorCode::CredentialConflict);
    }
    ApiError::new(ErrorCode::Internal)
}

fn declared_length(headers: &HeaderMap, max: usize) -> ApiResult<()> {
    let value = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| ApiError::new(ErrorCode::LengthRequired))?;
    let length: usize = value
        .parse()
        .map_err(|_| ApiError::new(ErrorCode::LengthRequired))?;
    if length > max {
        return Err(ApiError::new(ErrorCode::PayloadTooLarge));
    }
    if length < NONCE_END {
        return Err(ApiError::new(ErrorCode::MalformedEnvelope));
    }
    Ok(())
}

async fn read_until(
    body: &mut Body,
    out: &mut Vec<u8>,
    target: usize,
    max: usize,
) -> ApiResult<()> {
    while out.len() < target {
        let Some(frame) = body.frame().await else {
            return Ok(());
        };
        let frame = frame.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
        if let Ok(data) = frame.into_data() {
            append(out, data.as_ref(), max)?;
        }
    }
    Ok(())
}

async fn read_rest(body: &mut Body, out: &mut Vec<u8>, max: usize) -> ApiResult<()> {
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| ApiError::new(ErrorCode::MalformedEnvelope))?;
        if let Ok(data) = frame.into_data() {
            append(out, data.as_ref(), max)?;
        }
    }
    Ok(())
}

fn append(out: &mut Vec<u8>, data: &[u8], max: usize) -> ApiResult<()> {
    if out.len().saturating_add(data.len()) > max {
        return Err(ApiError::new(ErrorCode::PayloadTooLarge));
    }
    out.extend_from_slice(data);
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use looklab_upload::{CommunitySnapshotVersion, ControlSettings, Limits, Nonce, RenderClass};

    use super::*;
    use crate::config::{Config, PowConfig, SiteConfig};

    #[tokio::test]
    async fn colour_clarity_rejection_exposes_a_safe_reason() {
        use looklab_upload::{ControlEntry, ControlKey, SettingSource, SimKey, StepIndex};

        let record = BodyRecord {
            make: "Fujifilm".to_owned(),
            model: "X100VI".to_owned(),
            exif_aliases: Vec::new(),
            schema: looklab_schema::validate_control_schema(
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
      - key: highlight_tone
        type: decimal
        range: [-2, 4]
        step: 1/2
        default: 0
        look_affecting: true
        affects: [tone]
        makernote: { tag: HighlightTone, encoding: { scale: -16 } }
      - key: clarity
        type: int
        range: [-5, 5]
        step: 1
        default: 0
        look_affecting: false
        spatial: true
        tolerated: [0]
        makernote: { tag: Clarity, encoding: { scale: 1000 } }
      - key: noise_reduction
        type: int
        range: [-4, 4]
        step: 1
        default: 0
        look_affecting: false
        spatial: true
        tolerated: any
    solve_plan:
      - stage: tone
        controls: [highlight_tone]
"#,
            )
            .expect("synthetic schema"),
        };
        let validate = |clarity| {
            let settings = ControlSettings::new(
                [
                    ("clarity", clarity),
                    ("highlight_tone", 0),
                    ("noise_reduction", -4),
                ]
                .into_iter()
                .map(|(key, step)| {
                    ControlEntry::new(
                        ControlKey::new(key).unwrap(),
                        StepIndex::new(step),
                        SettingSource::Reproduced,
                    )
                })
                .collect(),
            )
            .unwrap();
            validate_settings(
                &record,
                "1.31",
                &SimKey::new("provia").unwrap(),
                None,
                &settings,
                false,
                false,
            )
        };
        assert_eq!(validate(0), Ok(()));
        let problem = validate(3).expect_err("valid camera setting outside fitting domain");
        assert_eq!(
            problem,
            SettingsProblem::SpatialNotTolerated(ControlKey::new("clarity").unwrap())
        );
        let response = settings_error(problem).into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            serde_json::json!({"error": "SCHEMA_INVALID", "reason": "SPATIAL_NOT_TOLERATED"})
        );
        assert_eq!(
            validate(6),
            Err(SettingsProblem::StepOutOfRange(
                ControlKey::new("clarity").unwrap()
            ))
        );
    }

    async fn state() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().expect("temp dir");
        let secret = dir.path().join("server-secret");
        std::fs::write(&secret, [9u8; 32]).expect("server secret");
        let snapshot = dir.path().join("community");
        std::fs::create_dir_all(&snapshot).expect("snapshot dir");
        let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
        let config = Config {
            bind: "127.0.0.1:0".parse().expect("bind"),
            db_path: dir.path().join("looklab.sqlite3"),
            blob_dir: dir.path().join("blobs"),
            rp_id: "looklab.example".to_owned(),
            origin: "https://looklab.example".to_owned(),
            server_secret_path: secret,
            bodies_dir: data.join("bodies"),
            manuals_dir: data.join("manuals"),
            snapshot_dir: snapshot,
            nonce_ttl: Duration::from_secs(300),
            registration_ttl: Duration::from_secs(300),
            body_timeout: Duration::from_secs(30),
            blob_retention_days: 30,
            session_idle: 30 * 86_400,
            session_absolute: 365 * 86_400,
            cors_origins: Vec::new(),
            site: SiteConfig::default(),
            pow: PowConfig {
                memory_kib: 8,
                iterations: 1,
                difficulty_bits_per_image: 5.0,
            },
            limits: Limits {
                max_body_bytes: 1 << 20,
                max_manifest_bytes: 1 << 16,
                max_images: 8,
                max_blob_bytes: 1 << 16,
                max_batches: 8,
                max_attestations: 8,
            },
        };
        let state = AppState::new(config).await.expect("state");
        (dir, state)
    }

    #[tokio::test]
    async fn upload_limits_do_not_spend_attempts_and_exhaustion_is_batch_scoped() {
        use looklab_samples::{
            InputSpace, OutputSpace, PatchId, PatchRow, PatchTable, PatchTableHeader, PrepVersion,
        };
        use looklab_upload::{
            BatchManifest, BlobKind, ControlEntry, ControlKey, EnvelopeParts,
            FirmwareVersionString, ManifestImage, ManifestMetadata, PowSolutions, SendManifest,
            SessionSignature, SettingSource, SimKey, StepIndex, encode_envelope, manifest_hash,
            send_manifest_hash, solve,
        };
        use p256::ecdsa::{Signature, SigningKey, signature::Signer};
        use sha2::{Digest as _, Sha256};
        use std::time::Instant;
        use tower::ServiceExt as _;

        let (_dir, state) = state().await;
        let state = Arc::new(state);
        let app = crate::router(state.clone());
        let credential = CredentialId::new();
        sqlx::query(
            "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
             VALUES (?, ?, '{}', 0)",
        )
        .bind(credential.as_str())
        .bind(credential.as_str().as_bytes())
        .execute(&state.db)
        .await
        .unwrap();
        let key = SigningKey::from_slice(&[2; 32]).unwrap();
        let token = crate::ids::StatusToken::generate().unwrap();
        let mut tx = state.db.begin().await.unwrap();
        store::insert_session(
            &mut tx,
            &credential,
            &token.hash(),
            key.verifying_key()
                .to_sec1_point(false)
                .as_bytes()
                .try_into()
                .unwrap(),
            now_unix() + 3600,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let nonce = Nonce::from_bytes([3; 32]);
        store::issue_nonce(&state.db, &nonce, 300).await.unwrap();

        let table = PatchTable::new(
            PatchTableHeader {
                n: 1,
                input_space: InputSpace::CameraRgbWbLinear,
                output_space: OutputSpace::Srgb,
                prep_version: PrepVersion::new(1),
            },
            vec![PatchRow {
                id: PatchId::new(2),
                in_mean: [0.1, 0.2, 0.3],
                in_std: [0.01, 0.02, 0.03],
                out_mean: [0.4, 0.5, 0.6],
                out_std: [0.02, 0.02, 0.02],
            }],
        )
        .unwrap();
        let blobs = vec![looklab_samples::encode_patch_table(&table).unwrap()];
        let manifest = BatchManifest {
            kind: looklab_upload::ContributionKind::Library,
            intent: looklab_upload::Intent::Native,
            render_class: RenderClass::Colour,
            monochrome_authorization: None,
            body: BodyId::new("fujifilm/x-t5").unwrap(),
            firmware_version: FirmwareVersionString::new("2.10").unwrap(),
            sim_key: SimKey::new("classic_chrome").unwrap(),
            community_snapshot_version: CommunitySnapshotVersion::SHIPPED,
            settings: ControlSettings::new(
                [
                    "color",
                    "color_chrome_effect",
                    "color_chrome_fx_blue",
                    "dynamic_range",
                    "highlight_tone",
                    "shadow_tone",
                    "wb_shift_b",
                    "wb_shift_r",
                ]
                .into_iter()
                .map(|key| {
                    ControlEntry::new(
                        ControlKey::new(key).unwrap(),
                        StepIndex::new(0),
                        SettingSource::Reproduced,
                    )
                })
                .collect(),
            )
            .unwrap(),
            images: vec![ManifestImage {
                meta: ManifestMetadata {
                    make: Some("Fujifilm".to_owned()),
                    model: Some("X-T5".to_owned()),
                    firmware: Some("2.10".to_owned()),
                    lens_model: Some("XF 23mm F1.4".to_owned()),
                    focal_length_mm: Some(23.0),
                    iso: Some(400),
                    shutter_seconds: Some(0.008),
                    aperture_f_number: Some(1.4),
                    exposure_compensation_ev: Some(-0.33),
                    as_shot_wb: None,
                    capture_month: None,
                    software: Some("X-T5 Ver.2.10".to_owned()),
                    render_tag: None,
                    render_tag_malformed: false,
                    look: Some(looklab_upload::LookSettings::default()),
                },
                rerender_group: None,
                blob_sha256: Sha256::digest(&blobs[0]).into(),
                blob_kind: BlobKind::PatchTable,
            }],
        };
        let mut sibling = manifest.clone();
        sibling.sim_key = SimKey::new("provia").unwrap();
        let send = SendManifest::canonical(vec![manifest_hash(&manifest), manifest_hash(&sibling)])
            .unwrap();
        let signature: Signature =
            key.sign(Challenge::for_send(&nonce, &send_manifest_hash(&send)).as_bytes());
        let signature = SessionSignature::from_bytes(signature.to_bytes().into());
        let standing = store::credential_standing(&state.db, &credential)
            .await
            .unwrap()
            .unwrap();
        let params = state.trust.pow_params(standing);
        let challenge = Challenge::new(&nonce, &manifest_hash(&manifest));
        let invalid_proof = (0..1024)
            .map(|candidate| PowSolutions::new([candidate; 16]))
            .find(|proof| looklab_upload::verify(&challenge, 1, &params, proof).is_err())
            .expect("invalid proof");
        let valid_proof = solve(
            &Challenge::new(&nonce, &manifest_hash(&sibling)),
            1,
            &params,
            0,
        )
        .unwrap();
        let encode = |manifest: &BatchManifest, pow: &PowSolutions| {
            encode_envelope(&EnvelopeParts {
                nonce,
                send_manifest: &send,
                manifest,
                session_signature: &signature,
                pow,
                serial: None,
                blobs: &blobs,
            })
        };
        let bad = encode(&manifest, &invalid_proof);
        let good = encode(&sibling, &valid_proof);
        let post = |body: Vec<u8>| {
            app.clone().oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/upload")
                    .header(header::AUTHORIZATION, format!("Bearer {}", token.as_str()))
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, body.len())
                    .body(Body::from(body))
                    .unwrap(),
            )
        };
        let assert_error = |response: Response,
                            status: StatusCode,
                            retry: Option<&'static str>,
                            json: serde_json::Value| async move {
            assert_eq!(response.status(), status);
            assert_eq!(
                response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .map(|value| value.to_str().unwrap()),
                retry
            );
            let body = response.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                json
            );
        };
        let now = Instant::now();
        state.rate_limiter.set_test_time(now);
        for _ in 0..60 {
            assert!(state.rate_limiter.check(&RateKey::GlobalUpload));
        }
        for _ in 0..4 {
            assert_error(
                post(bad.clone()).await.unwrap(),
                StatusCode::TOO_MANY_REQUESTS,
                Some("1"),
                serde_json::json!({"error": "RATE_LIMITED", "reason": "UPLOAD_GLOBAL_LIMIT"}),
            )
            .await;
        }
        state
            .rate_limiter
            .set_test_time(now + Duration::from_secs(30));
        let credential_key = RateKey::Action {
            action: Action::Upload,
            credential,
        };
        for _ in 0..30 {
            assert!(state.rate_limiter.check(&credential_key));
        }
        for _ in 0..4 {
            assert_error(
                post(bad.clone()).await.unwrap(),
                StatusCode::TOO_MANY_REQUESTS,
                Some("5"),
                serde_json::json!({"error": "RATE_LIMITED", "reason": "UPLOAD_CREDENTIAL_LIMIT"}),
            )
            .await;
        }
        state
            .rate_limiter
            .set_test_time(now + Duration::from_secs(60));
        for _ in 0..3 {
            assert_error(
                post(bad.clone()).await.unwrap(),
                StatusCode::BAD_REQUEST,
                None,
                serde_json::json!({"error": "POW_INVALID"}),
            )
            .await;
        }
        assert_error(
            post(bad).await.unwrap(),
            StatusCode::CONFLICT,
            None,
            serde_json::json!({"error": "BATCH_ATTEMPTS_EXHAUSTED"}),
        )
        .await;
        assert_eq!(post(good).await.unwrap().status(), StatusCode::CREATED);
    }

    fn contribution(credential: &CredentialId) -> NewContribution {
        NewContribution {
            id: ContributionId::new(),
            credential_id: credential.clone(),
            manifest_hash: [0; 32],
            send_nonce: Nonce::from_bytes([1; 32]),
            session_token_hash: [0; 32],
            pow: "[]".to_owned(),
            kind: crate::store::ContributionKind::Library,
            serial_hmac: None,
            intent: IntentKind::Native,
            target_look: None,
            card: None,
            body_id: "fujifilm/x-t5".to_owned(),
            firmware_version: "1.0".to_owned(),
            sim_key: "sim".to_owned(),
            settings_json: "{}".to_owned(),
            normalized_settings: ControlSettings::new(Vec::new()).expect("settings"),
            community_snapshot_version: CommunitySnapshotVersion::new(0),
            schema_snapshot_version: None,
            render_class: RenderClass::Colour,
            monochrome_authorization: None,
            deferred_until: None,
            status: crate::store::ContributionStatus::Pending,
            images: Vec::new(),
        }
    }

    #[tokio::test]
    async fn completion_rechecks_the_intake_block_after_staging() {
        let (_dir, state) = state().await;
        let credential = CredentialId::new();
        sqlx::query(
            "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
             VALUES (?, ?, '{}', 0)",
        )
        .bind(credential.as_str())
        .bind(credential.as_str().as_bytes())
        .execute(&state.db)
        .await
        .expect("credential");

        let hash = [7u8; 32];
        let attempt = BlobAttemptId::new();
        crate::store::stage_blobs(&state.db, &attempt, &[hash], now_unix() + 60)
            .await
            .expect("stage");
        sqlx::query(
            "INSERT INTO credential_intake_blocks
             (credential_id, moderator_credential, reason, blocked_at)
             VALUES (?, 'cli', 'test', 0)",
        )
        .bind(credential.as_str())
        .execute(&state.db)
        .await
        .expect("block");
        let staged = StagedUpload {
            attempt,
            hashes: vec![hash],
            blobs: Arc::new(vec![vec![1, 2, 3]]),
            store: state.blobs.clone(),
            expires_at: now_unix() + store::STAGED_TTL_SECONDS,
        };
        let contribution = contribution(&credential);
        let id = contribution.id.clone();
        let error = complete(
            &state,
            contribution,
            &staged,
            None,
            None,
            IntakeCommit {
                awaiting_settings: false,
                priority: false,
                active_version: CommunitySnapshotVersion::SHIPPED,
                provisional: None,
            },
        )
        .await
        .expect_err("blocked completion");
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM contributions WHERE id = ?")
            .bind(id.as_str())
            .fetch_one(&state.db)
            .await
            .expect("contribution count");
        assert_eq!(count, 0);
    }
}
