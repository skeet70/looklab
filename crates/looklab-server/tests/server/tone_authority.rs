// SPDX-License-Identifier: AGPL-3.0-or-later
use super::*;

fn old_tone_schema() -> String {
    snapshot_schema(mapped_color()).replace("step: 0.5", "step: 1.0")
}

fn tone_settings(step: i64) -> ControlSettings {
    with_source(&valid_settings(), reproduced("highlight_tone", step))
}

#[tokio::test(flavor = "multi_thread")]
async fn stale_tone_steps_cannot_change_physical_meaning() {
    let mut server = TestServer::start_with_community(|dir| {
        write_snapshot(dir, 2, mapped_color());
        std::fs::write(dir.join("v2/bodies/fujifilm-x-t5.yaml"), old_tone_schema())
            .expect("old integer tone schema");
        write_snapshot(dir, 3, mapped_color());
    })
    .await;
    let (old, blobs) = manifest_at(CommunitySnapshotVersion::new(2), tone_settings(1));
    let (status, body) = server.upload_manifest(&old, &blobs, None).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "stale nonzero tone: {body}"
    );
    assert_eq!(body["error"], "SCHEMA_INVALID");
    assert_eq!(body["action"], "reload_and_prepare");

    let (current, blobs) = manifest_at(CommunitySnapshotVersion::new(3), tone_settings(1));
    let (status, body) = server.upload_manifest(&current, &blobs, None).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "current half-step tone: {body}"
    );

    let (unchanged, blobs) = manifest_at(CommunitySnapshotVersion::new(2), tone_settings(0));
    let (status, body) = server.upload_manifest(&unchanged, &blobs, None).await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "unchanged physical tone: {body}"
    );
}

async fn old_authority() -> TestServer {
    let dir = tempfile::tempdir().expect("temp dir");
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let data = dir.path().join("data");
    for sub in ["bodies", "interfaces"] {
        copy_shipped_documents(&shipped.join(sub), &data.join(sub));
    }
    std::fs::write(data.join("bodies/fujifilm-x-t5.yaml"), old_tone_schema())
        .expect("old integer tone schema");
    TestServer::start_in(dir, data.join("bodies"), |_| {}).await
}

#[tokio::test(flavor = "multi_thread")]
async fn physical_lattice_approval_with_no_receipts_is_allowed() {
    let mut server = old_authority().await;
    let token = server.moderator_token().await;
    let (status, body) = server
        .submit_proposal("schema_change", &snapshot_schema(mapped_color()), &[], true)
        .await;
    assert_eq!(status, StatusCode::CREATED, "proposal: {body}");
    let proposal = body["view"]["id"].as_str().expect("proposal id").to_owned();
    let (status, body) = server
        .decide(&token, &proposal, "correct the half-step lattice")
        .await;
    assert_eq!(status, StatusCode::OK, "approval: {body}");
    assert_eq!(body["snapshot"]["version"], 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn physical_lattice_approval_cannot_reinterpret_existing_receipts() {
    let mut server = old_authority().await;
    let (manifest, blobs) = manifest(tone_settings(1));
    let (status, body) = server.upload_manifest(&manifest, &blobs, None).await;
    assert_eq!(status, StatusCode::CREATED, "old receipt: {body}");
    let receipt = body["contribution_id"]
        .as_str()
        .expect("receipt id")
        .to_owned();
    let token = server.moderator_token().await;
    let (status, body) = server
        .submit_proposal("schema_change", &snapshot_schema(mapped_color()), &[], true)
        .await;
    assert_eq!(status, StatusCode::CREATED, "proposal: {body}");
    let proposal = body["view"]["id"].as_str().expect("proposal id").to_owned();
    let (status, body) = server
        .decide(&token, &proposal, "correct the half-step lattice")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "approval: {body}");
    let row: (String, Option<i64>) =
        sqlx::query_as("SELECT status, published_version FROM proposals WHERE id = ?")
            .bind(&proposal)
            .fetch_one(&server.db)
            .await
            .expect("proposal status");
    assert_eq!(row, ("pending".to_owned(), None));
    assert!(!server.dir.path().join("community/v1").exists());
    let json: String =
        sqlx::query_scalar("SELECT normalized_settings FROM contributions WHERE id = ?")
            .bind(receipt)
            .fetch_one(&server.db)
            .await
            .expect("receipt settings");
    assert_eq!(
        serde_json::from_str::<ControlSettings>(&json).expect("settings"),
        tone_settings(1)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn pending_physical_lattice_approval_blocks_new_receipts_until_activation() {
    let mut server = old_authority().await;
    let token = server.moderator_token().await;
    let (status, body) = server
        .submit_proposal("schema_change", &snapshot_schema(mapped_color()), &[], true)
        .await;
    assert_eq!(status, StatusCode::CREATED, "proposal: {body}");
    let proposal = body["view"]["id"].as_str().expect("proposal id").to_owned();
    sqlx::query(
        "CREATE TRIGGER fail_lattice_activation
         BEFORE INSERT ON community_snapshot_activation
         BEGIN SELECT RAISE(ABORT, 'activation fault'); END",
    )
    .execute(&server.db)
    .await
    .expect("activation fault");
    let (status, body) = server
        .decide(&token, &proposal, "correct the half-step lattice")
        .await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "approval: {body}"
    );
    let pending: (String, i64) =
        sqlx::query_as("SELECT publication, published_version FROM proposals WHERE id = ?")
            .bind(&proposal)
            .fetch_one(&server.db)
            .await
            .expect("pending activation");
    assert_eq!(pending, ("pending".to_owned(), 1));

    let (manifest, blobs) = manifest(tone_settings(1));
    let (status, body) = server.upload_manifest(&manifest, &blobs, None).await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "old lattice upload: {body}"
    );
    assert_eq!(body["error"], "SCHEMA_INVALID");
    assert_eq!(body["action"], "reload_and_prepare");
    let receipts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM contributions")
        .fetch_one(&server.db)
        .await
        .expect("retained receipts");
    assert_eq!(receipts, 0);
}
