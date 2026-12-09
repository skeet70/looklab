// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;
use looklab_upload::{
    DrPriorityEvidence, PendingMode, canonical_manifest_bytes_for, encode_envelope_versioned,
    manifest_hash_bytes,
};

fn priority_manifest() -> (BatchManifest, Vec<Vec<u8>>) {
    let settings = ControlSettings::new(
        valid_settings()
            .entries()
            .iter()
            .filter(|entry| {
                !matches!(
                    entry.key.as_str(),
                    "dynamic_range" | "highlight_tone" | "shadow_tone"
                )
            })
            .cloned()
            .collect(),
    )
    .unwrap();
    let (mut manifest, blobs) = manifest(settings);
    for image in &mut manifest.images {
        image.meta.look = Some(looklab_upload::LookSettings {
            film_mode: Some(looklab_upload::Tagged {
                raw: 0x0600,
                value: Some(looklab_upload::FilmMode::ClassicChrome),
            }),
            highlight_tone: Some(looklab_upload::Tagged {
                raw: 0,
                value: Some(0.0),
            }),
            shadow_tone: Some(looklab_upload::Tagged {
                raw: 0,
                value: Some(0.0),
            }),
            ..Default::default()
        });
    }
    (manifest, blobs)
}

fn pending_hash(manifest: &BatchManifest, pending: &PendingMode) -> ManifestHash {
    manifest_hash_bytes(&canonical_manifest_bytes_for(manifest, Some(pending)))
}

fn pending_envelope(
    nonce: Nonce,
    send: &SendManifest,
    manifest: &BatchManifest,
    blobs: &[Vec<u8>],
    pending: &PendingMode,
    signature: &SessionSignature,
) -> Vec<u8> {
    let pow = solve(
        &Challenge::new(&nonce, &pending_hash(manifest, pending)),
        manifest.images.len() as u32,
        &pow_params(),
        0,
    )
    .unwrap();
    let serial = RawSerial::new(SERIAL.as_bytes()).unwrap();
    encode_envelope_versioned(
        &EnvelopeParts {
            nonce,
            send_manifest: send,
            manifest,
            session_signature: signature,
            pow: &pow,
            serial: Some(&serial),
            blobs,
        },
        Some(pending),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn priority_pending_and_ordinary_sibling_remain_separate() {
    let mut server = TestServer::start().await;
    let (manifest, blobs) = priority_manifest();
    let (status, response) = server.upload_manifest(&manifest, &blobs, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "V5 missing DR: {response}");
    let raw = DrPriorityEvidence {
        selector: Some(1),
        auto_strength: Some(2),
        fixed_strength: None,
    };
    let pending = PendingMode::DynamicRangePriority(vec![raw; manifest.images.len()]);
    let (ordinary, ordinary_blobs) = super::manifest(valid_settings());
    let send = SendManifest::canonical(vec![
        pending_hash(&manifest, &pending),
        manifest_hash(&ordinary),
    ])
    .unwrap();
    let nonce = server.nonce().await;
    let signature =
        server.session_signature(&Challenge::for_send(&nonce, &send_manifest_hash(&send)));
    let bytes = pending_envelope(nonce, &send, &manifest, &blobs, &pending, &signature);
    let (status, body) = server.upload_bytes(bytes).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["contribution_id"].as_str().unwrap().to_owned();
    let state: (String, bool, i64, String, String) = sqlx::query_as("SELECT status, serial_hmac IS NULL, deferred_until-created_at, body_id, sim_key FROM contributions WHERE id=?")
        .bind(&id).fetch_one(&server.db).await.unwrap();
    assert_eq!(
        state,
        (
            "quarantined".to_owned(),
            true,
            180 * 86_400,
            "fujifilm/x-t5".to_owned(),
            "classic_chrome".to_owned()
        )
    );
    let images: Vec<(String, String, String, String)> = sqlx::query_as("SELECT status, status_reason, meta, native_sim FROM contribution_images WHERE contribution_id=?")
        .bind(&id).fetch_all(&server.db).await.unwrap();
    assert_eq!(images.len(), 2);
    for (status, reason, meta, sim) in images {
        assert_eq!(status, "quarantined");
        assert_eq!(sim, "classic_chrome");
        assert!(reason.contains("recorded, not yet used in fitting or matching"));
        let meta: Value = serde_json::from_str(&meta).unwrap();
        assert_eq!(
            meta["dynamic_range_priority"],
            serde_json::to_value(raw).unwrap()
        );
        let old: ManifestMetadata = serde_json::from_value(meta).unwrap();
        assert_eq!(old.look.unwrap().highlight_tone.unwrap().raw, 0);
    }
    let (jobs, scopes, unmapped, promotions, expiry): (i64, i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM jobs WHERE kind='consistency_score'), (SELECT COUNT(*) FROM model_photo_fit_scopes), (SELECT COUNT(*) FROM unmapped_contributions), (SELECT COUNT(*) FROM audit_log WHERE type='manual_confirmation_promotion'), (SELECT COUNT(*) FROM deferred_expiries WHERE contribution_id=?)"
    ).bind(&id).fetch_one(&server.db).await.unwrap();
    assert_eq!(
        (jobs, scopes, unmapped, promotions, expiry),
        (0, 0, 0, 0, 1)
    );
    let (status, body) = server
        .post_signed(
            "/api/contributions/renew",
            "renew-settings-retention",
            id.as_bytes(),
            json!({"contribution_ids": [id]}),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let bytes = send_envelope(nonce, &send, &ordinary, &ordinary_blobs, &signature);
    let (status, body) = server.upload_bytes(bytes).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let (jobs, scopes): (i64, i64) = sqlx::query_as("SELECT (SELECT COUNT(*) FROM jobs WHERE kind='consistency_score'), (SELECT COUNT(*) FROM model_photo_fit_scopes)").fetch_one(&server.db).await.unwrap();
    assert_eq!((jobs, scopes), (1, 1));
    let feed = server.feed().await;
    let contribution = feed["activities"][0]["contributions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
        .unwrap();
    assert_eq!(contribution["status"], "quarantined");
    assert_eq!(contribution["waiting"]["reason"], "dynamic_range_priority");
    let generations: Vec<(String, i64)> = sqlx::query_as(
        "SELECT subject_key, generation FROM model_pending_work ORDER BY subject_key",
    )
    .fetch_all(&server.db)
    .await
    .unwrap();
    let mut payload = server.signed_fields("withdraw", id.as_bytes()).await;
    payload["contribution_ids"] = json!([id]);
    let (status, body) =
        post_json_with_token(&server.app, "/api/withdraw", &server.token, &payload).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id=?")
        .bind(&id)
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(status, "withdrawn");
    let after: Vec<(String, i64)> = sqlx::query_as(
        "SELECT subject_key, generation FROM model_pending_work ORDER BY subject_key",
    )
    .fetch_all(&server.db)
    .await
    .unwrap();
    assert_eq!(generations, after);
    let metadata: Vec<String> =
        sqlx::query_scalar("SELECT meta FROM contribution_images WHERE contribution_id=?")
            .bind(&id)
            .fetch_all(&server.db)
            .await
            .unwrap();
    for meta in metadata {
        let meta: Value = serde_json::from_str(&meta).unwrap();
        assert!(meta.get("dynamic_range_priority").is_none());
        let old: ManifestMetadata = serde_json::from_value(meta).unwrap();
        assert_eq!(old.look.unwrap().highlight_tone.unwrap().raw, 0);
    }
    let feed = server.feed().await;
    let contribution = feed["activities"][0]["contributions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == id)
        .unwrap();
    assert!(contribution["waiting"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn priority_conflict_and_strength_absence_are_retained() {
    let server = TestServer::start().await;
    let (manifest, blobs) = priority_manifest();
    for (raw, expected) in [
        (
            DrPriorityEvidence {
                selector: Some(0),
                auto_strength: Some(1),
                fixed_strength: None,
            },
            "conflicting",
        ),
        (
            DrPriorityEvidence {
                selector: Some(1),
                auto_strength: None,
                fixed_strength: None,
            },
            "strength not recorded",
        ),
    ] {
        let pending = PendingMode::DynamicRangePriority(vec![raw; manifest.images.len()]);
        let send = SendManifest::canonical(vec![pending_hash(&manifest, &pending)]).unwrap();
        let nonce = server.nonce().await;
        let signature =
            server.session_signature(&Challenge::for_send(&nonce, &send_manifest_hash(&send)));
        let bytes = pending_envelope(nonce, &send, &manifest, &blobs, &pending, &signature);
        let (status, body) = server.upload_bytes(bytes).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let images: Vec<(String, String)> = sqlx::query_as(
            "SELECT status_reason, meta FROM contribution_images WHERE contribution_id=?",
        )
        .bind(body["contribution_id"].as_str().unwrap())
        .fetch_all(&server.db)
        .await
        .unwrap();
        assert_eq!(images.len(), 2);
        for (reason, meta) in images {
            assert!(reason.contains(expected), "{reason}");
            let meta: Value = serde_json::from_str(&meta).unwrap();
            assert_eq!(
                meta["dynamic_range_priority"],
                serde_json::to_value(raw).unwrap()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn priority_requires_genuine_identity_simulation_and_independent_controls() {
    let server = TestServer::start().await;
    let (status, _, bytes) = send(
        &server.app,
        Request::builder()
            .method("POST")
            .uri("/api/nonce")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let nonce_response: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(nonce_response["upload_versions"], json!([5, 6]));
    let raw = DrPriorityEvidence {
        selector: Some(1),
        auto_strength: Some(1),
        fixed_strength: None,
    };
    for (change, expected) in [
        (0, "SCHEMA_INVALID"),
        (1, "SCHEMA_INVALID"),
        (2, "BODY_UNKNOWN"),
    ] {
        let (mut manifest, blobs) = priority_manifest();
        match change {
            0 => manifest.settings = ControlSettings::new(Vec::new()).unwrap(),
            1 => manifest.images[0].meta.look.as_mut().unwrap().film_mode = None,
            _ => manifest.images[0].meta.model = Some("Not X-T5".to_owned()),
        }
        let pending = PendingMode::DynamicRangePriority(vec![raw; manifest.images.len()]);
        let send = SendManifest::canonical(vec![pending_hash(&manifest, &pending)]).unwrap();
        let nonce = server.nonce().await;
        let signature =
            server.session_signature(&Challenge::for_send(&nonce, &send_manifest_hash(&send)));
        let bytes = pending_envelope(nonce, &send, &manifest, &blobs, &pending, &signature);
        let (status, body) = server.upload_bytes(bytes).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], expected);
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM contributions")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
