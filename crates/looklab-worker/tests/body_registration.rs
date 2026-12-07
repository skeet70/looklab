// SPDX-License-Identifier: AGPL-3.0-or-later

use std::path::Path;

use looklab_publish::{MappingStatus, SiteIndex};
use looklab_schema::{BodyId, body_export_path, schema_export_path};
use looklab_server::{AppState, Config, register_body};
use looklab_worker::publish::{PublishConfig, publish_with_pool};

#[tokio::test]
async fn registered_body_publishes_without_an_installed_transform() {
    let dir = tempfile::tempdir().unwrap();
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let mut config = Config::load(None).unwrap();
    config.db_path = dir.path().join("db.sqlite");
    config.snapshot_dir = dir.path().join("community");
    config.server_secret_path = dir.path().join("secret");
    config.blob_dir = dir.path().join("blobs");
    config.bodies_dir = data.join("bodies");
    config.manuals_dir = data.join("manuals/fujifilm-x100vi.yaml");
    let state = AppState::new(config.clone()).await.unwrap();
    let body = BodyId::new("fujifilm/x100vi").unwrap();
    let registered = register_body(&state, &body).await.unwrap();
    let snapshot = config
        .snapshot_dir
        .join(format!("v{}", registered.snapshot.version));
    assert!(snapshot.join(body_export_path(&body)).is_file());
    assert!(snapshot.join(schema_export_path(&body)).is_file());
    let automatic: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE type = 'body_auto_registered'
         AND json_extract(payload, '$.body') = ? AND json_extract(payload, '$.snapshot_hash') = ?",
    )
    .bind(body.as_str())
    .bind(&registered.snapshot.content_hash)
    .fetch_one(&state.db)
    .await
    .unwrap();
    assert_eq!(automatic, 1);
    let moderated: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM moderation_decisions")
        .fetch_one(&state.db)
        .await
        .unwrap();
    assert_eq!(moderated, 0);
    let out = dir.path().join("site");
    let publish = PublishConfig {
        db: config.db_path,
        blobs: config.blob_dir,
        manuals: config.manuals_dir,
        snapshot_dir: config.snapshot_dir,
        transforms: dir.path().join("empty-transforms"),
        data,
        out: out.clone(),
    };
    publish_with_pool(&state.db, &publish).await.unwrap();
    let index: SiteIndex =
        serde_json::from_slice(&std::fs::read(out.join("data/index.json")).unwrap()).unwrap();
    assert_eq!(
        index.community_snapshot_version,
        registered.snapshot.version
    );
    let entry = index.bodies.iter().find(|entry| entry.id == body).unwrap();
    assert_eq!(entry.mapping_status, MappingStatus::Provisional);
    assert!(entry.preparation.is_ready());
}
