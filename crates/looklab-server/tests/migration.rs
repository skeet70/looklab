// SPDX-License-Identifier: AGPL-3.0-or-later

use looklab_trust::{Scope, ScopeRule};
use looklab_upload::{BodyId, LookSlug};
use sqlx::SqlitePool;
use sqlx::sqlite::SqlitePoolOptions;

async fn legacy_pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory database");
    sqlx::raw_sql(include_str!("../migrations/0001_init.sql"))
        .execute(&pool)
        .await
        .expect("initial schema");
    sqlx::query(
        "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
         VALUES ('subject', x'01', '{}', 0), ('issuer', x'02', '{}', 0)",
    )
    .execute(&pool)
    .await
    .expect("credentials");
    let grant = Scope::new([ScopeRule::body_all_looks(
        BodyId::new("fujifilm/x-t5").expect("body"),
    )]);
    let rule_text = serde_json::to_string(&grant).expect("scope");
    for (id, scope) in [
        (
            "legacy-grant",
            r#"{"bodies":["fujifilm/x-t5"],"looks":["classic-chrome"]}"#,
        ),
        ("rule-grant", rule_text.as_str()),
    ] {
        sqlx::query(
            "INSERT INTO grants
             (id, subject_credential, role_or_tier, scope, granted_by, reason, granted_at)
             VALUES (?, 'subject', 'seeder', ?, 'issuer', 'legacy', 0)",
        )
        .bind(id)
        .bind(scope)
        .execute(&pool)
        .await
        .expect("legacy grant");
    }
    sqlx::query(
        "INSERT INTO endorsements
         (id, issuer_credential, subject_credential, scope, reason, issued_at)
         VALUES ('endorsement', 'issuer', 'subject',
                 '{\"bodies\":[\"fujifilm/x-t5\"],\"looks\":[\"classic-chrome\"]}', 'legacy', 0)",
    )
    .execute(&pool)
    .await
    .expect("legacy endorsement");
    sqlx::raw_sql(include_str!("../migrations/0002_scope_rules.sql"))
        .execute(&pool)
        .await
        .expect("scope migration");
    pool
}

#[tokio::test]
async fn legacy_or_scope_migrates_to_rule_lists() {
    let pool = legacy_pool().await;
    let legacy: String = sqlx::query_scalar("SELECT scope FROM grants WHERE id = 'legacy-grant'")
        .fetch_one(&pool)
        .await
        .expect("legacy grant");
    let legacy: Scope = serde_json::from_str(&legacy).expect("legacy scope");
    let body = BodyId::new("fujifilm/x-t5").expect("body");
    let look = LookSlug::try_from("classic-chrome").expect("look");
    assert!(
        legacy
            .rules
            .contains(&ScopeRule::body_all_looks(body.clone()))
    );
    assert!(legacy.rules.contains(&ScopeRule::any_body(look.clone())));
    let rules: String = sqlx::query_scalar("SELECT scope FROM grants WHERE id = 'rule-grant'")
        .fetch_one(&pool)
        .await
        .expect("rule grant");
    let rules: Scope = serde_json::from_str(&rules).expect("rule scope");
    assert_eq!(rules.rules, vec![ScopeRule::body_all_looks(body)]);
    let endorsement: String =
        sqlx::query_scalar("SELECT scope FROM endorsements WHERE id = 'endorsement'")
            .fetch_one(&pool)
            .await
            .expect("endorsement");
    let endorsement: Scope = serde_json::from_str(&endorsement).expect("endorsement scope");
    assert_eq!(endorsement.rules.len(), 2);
}

#[tokio::test]
async fn bounty_tables_exist_after_migration() {
    let pool = legacy_pool().await;
    sqlx::raw_sql(include_str!("../migrations/0008_bounties.sql"))
        .execute(&pool)
        .await
        .expect("bounty migration");
    for table in [
        "recipe_observations",
        "recipe_scores",
        "recipe_residuals",
        "bounties",
    ] {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .expect("table count");
        assert_eq!(count, 1, "missing table {table}");
    }
}

#[tokio::test]
async fn lut_upload_tables_and_blob_references_exist_after_migration() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory database");
    sqlx::migrate!("./migrations")
        .run(&pool)
        .await
        .expect("migrations");
    for table in [
        "lut_uploads",
        "lut_imports",
        "lut_import_failures",
        "lut_blob_deletions",
    ] {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .expect("table count");
        assert_eq!(count, 1, "missing table {table}");
    }
    sqlx::query(
        "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
         VALUES ('lut-owner', x'03', '{}', 0)",
    )
    .execute(&pool)
    .await
    .expect("credential");
    sqlx::query(
        "INSERT INTO proposals
         (id, credential_id, type, payload, human_summary, evidence, status, created_at)
         VALUES ('lut-proposal', 'lut-owner', 'lut_look', '{}', 'x', '[]', 'pending', 0)",
    )
    .execute(&pool)
    .await
    .expect("proposal");
    let hash = [0xabu8; 32];
    sqlx::query(
        "INSERT INTO lut_uploads (proposal_id, sha256, credential_id, file, size, created_at)
         VALUES ('lut-proposal', ?, 'lut-owner', 'my-lut.cube', 4096, 0)",
    )
    .bind(hash.as_slice())
    .execute(&pool)
    .await
    .expect("upload");
    let referenced: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blob_references WHERE hash = ?")
        .bind("ab".repeat(32))
        .fetch_one(&pool)
        .await
        .expect("references");
    assert_eq!(referenced, 1);
}

#[tokio::test]
async fn new_manifest_tables_exist_after_migration() {
    let pool = legacy_pool().await;
    for table in [
        "look_versions",
        "version_manifests",
        "version_depends_on_root",
        "version_regating",
        "gate_failures",
    ] {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        )
        .bind(table)
        .fetch_one(&pool)
        .await
        .expect("table count");
        assert_eq!(count, 1, "missing table {table}");
    }
}

async fn moderation_pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory database");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .expect("foreign keys");
    sqlx::raw_sql(include_str!("../migrations/0001_init.sql"))
        .execute(&pool)
        .await
        .expect("initial schema");
    sqlx::raw_sql(include_str!(
        "../migrations/0035_contribution_moderation.sql"
    ))
    .execute(&pool)
    .await
    .expect("moderation schema");
    sqlx::query(
        "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
         VALUES ('subject', x'01', '{}', 0)",
    )
    .execute(&pool)
    .await
    .expect("credential");
    sqlx::query(
        "INSERT INTO contributions
         (id, credential_id, batch_manifest_hash, signature, pow, kind, intent, body_id,
          firmware_version, sim_key, settings, status, created_at)
         VALUES ('contribution', 'subject', x'00', x'00', 'pow', 'library', 'native',
                 'fujifilm/x-t5', '1.0', 'sim', '[]', 'accepted', 0)",
    )
    .execute(&pool)
    .await
    .expect("contribution");
    sqlx::query(
        "INSERT INTO contribution_images
         (id, contribution_id, samples_hash, n_samples, meta, status)
         VALUES ('image', 'contribution', x'00', 1, '{}', 'accepted')",
    )
    .execute(&pool)
    .await
    .expect("image");
    pool
}

#[tokio::test]
async fn contribution_moderation_state_is_append_only_and_sticky() {
    let pool = moderation_pool().await;
    sqlx::query(
        "INSERT INTO contribution_rejections
         (contribution_id, moderator_credential, reason, rejected_at)
         VALUES ('contribution', 'cli', 'bad', 1)",
    )
    .execute(&pool)
    .await
    .expect("rejection");
    sqlx::query(
        "INSERT INTO credential_intake_blocks
         (credential_id, moderator_credential, reason, blocked_at)
         VALUES ('subject', 'cli', 'bad', 1)",
    )
    .execute(&pool)
    .await
    .expect("block");
    sqlx::query("UPDATE contributions SET status = 'quarantined' WHERE id = 'contribution'")
        .execute(&pool)
        .await
        .expect("quarantine contribution");
    sqlx::query("UPDATE contribution_images SET status = 'quarantined' WHERE id = 'image'")
        .execute(&pool)
        .await
        .expect("quarantine image");

    sqlx::query("UPDATE contributions SET status = 'accepted' WHERE id = 'contribution'")
        .execute(&pool)
        .await
        .expect("automated contribution update");
    sqlx::query("UPDATE contribution_images SET status = 'accepted' WHERE id = 'image'")
        .execute(&pool)
        .await
        .expect("automated image update");
    let status: String =
        sqlx::query_scalar("SELECT status FROM contributions WHERE id = 'contribution'")
            .fetch_one(&pool)
            .await
            .expect("contribution status");
    assert_eq!(status, "quarantined");
    let image: String =
        sqlx::query_scalar("SELECT status FROM contribution_images WHERE id = 'image'")
            .fetch_one(&pool)
            .await
            .expect("image status");
    assert_eq!(image, "quarantined");

    assert!(
        sqlx::query("UPDATE contribution_rejections SET reason = 'changed'")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM contribution_rejections")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("UPDATE credential_intake_blocks SET reason = 'changed'")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM credential_intake_blocks")
            .execute(&pool)
            .await
            .is_err()
    );

    sqlx::query("UPDATE contributions SET status = 'withdrawn' WHERE id = 'contribution'")
        .execute(&pool)
        .await
        .expect("withdrawal remains allowed");
}

#[tokio::test]
async fn a_pre_cutover_status_token_is_read_only_and_cannot_authorize_an_action() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory database");
    for sql in [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0002_scope_rules.sql"),
        include_str!("../migrations/0003_proposals.sql"),
        include_str!("../migrations/0004_publication.sql"),
        include_str!("../migrations/0005_worker_bookkeeping.sql"),
        include_str!("../migrations/0006_worker_proposals.sql"),
        include_str!("../migrations/0007_fixture_uploads.sql"),
        include_str!("../migrations/0008_bounties.sql"),
        include_str!("../migrations/0009_card_contributions.sql"),
        include_str!("../migrations/0010_card_verifications.sql"),
        include_str!("../migrations/0011_browser_sessions.sql"),
        include_str!("../migrations/0012_fit_attempts.sql"),
        include_str!("../migrations/0013_setting_source.sql"),
        include_str!("../migrations/0014_look_listing.sql"),
        include_str!("../migrations/0015_publish_requests.sql"),
        include_str!("../migrations/0016_lut_dependencies.sql"),
        include_str!("../migrations/0017_look_reverts.sql"),
        include_str!("../migrations/0018_look_refit_requests.sql"),
        include_str!("../migrations/0019_send_manifests.sql"),
        include_str!("../migrations/0020_blob_staging.sql"),
        include_str!("../migrations/0021_deferred_monochrome.sql"),
        include_str!("../migrations/0022_manual_catalog.sql"),
        include_str!("../migrations/0023_manual_confirmation_withdrawal.sql"),
        include_str!("../migrations/0024_manual_confirmation_blocked_sends.sql"),
        include_str!("../migrations/0025_manual_confirmation_occurrences.sql"),
        include_str!("../migrations/0026_lut_uploads.sql"),
        include_str!("../migrations/0027_client_errors.sql"),
        include_str!("../migrations/0028_model_qualification.sql"),
        include_str!("../migrations/0029_pending_consumption.sql"),
        include_str!("../migrations/0030_recipe_source_binding.sql"),
        include_str!("../migrations/0031_snapshot_activation.sql"),
        include_str!("../migrations/0032_artifact_fit_diagnostic.sql"),
        include_str!("../migrations/0033_publication_history.sql"),
        include_str!("../migrations/0034_rendered_recipe_evidence.sql"),
        include_str!("../migrations/0035_contribution_moderation.sql"),
        include_str!("../migrations/0036_lut_preview_base.sql"),
        include_str!("../migrations/0037_operator_actor.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await.expect("migration");
    }
    sqlx::query(
        "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
         VALUES ('pre-cutover', x'01', '{}', 0)",
    )
    .execute(&pool)
    .await
    .expect("credential");
    let token_hash = [0xabu8; 32];
    sqlx::query(
        "INSERT INTO status_tokens (token_hash, credential_id, issued_at, revoked_at)
         VALUES (?, 'pre-cutover', 7, NULL)",
    )
    .bind(token_hash.as_slice())
    .execute(&pool)
    .await
    .expect("pre-cutover status token");

    sqlx::raw_sql(include_str!("../migrations/0038_session_keys.sql"))
        .execute(&pool)
        .await
        .expect("session key migration");

    let row: (i64, Option<Vec<u8>>, Option<i64>) = sqlx::query_as(
        "SELECT issued_at, session_public_key, revoked_at FROM sessions WHERE token_hash = ?",
    )
    .bind(token_hash.as_slice())
    .fetch_one(&pool)
    .await
    .expect("migrated session");
    assert_eq!(row.0, 7);
    assert!(row.1.is_none(), "a pre-cutover row has no session key");
    assert!(row.2.is_some_and(|revoked| revoked > 0), "{row:?}");

    // `store::session_for_token` reads exactly these three columns; a revoked
    // row is what makes the extractor answer TOKEN_UNKNOWN.
    let revoked: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM sessions WHERE token_hash = ?")
            .bind(token_hash.as_slice())
            .fetch_one(&pool)
            .await
            .expect("session lookup");
    assert!(revoked.is_some());
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'status_tokens'",
    )
    .fetch_one(&pool)
    .await
    .expect("table lookup");
    assert_eq!(count, 0, "status_tokens was renamed to sessions");
}

#[tokio::test]
async fn operator_actor_migration_keeps_existing_rows() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory database");
    for sql in [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0002_scope_rules.sql"),
        include_str!("../migrations/0003_proposals.sql"),
        include_str!("../migrations/0004_publication.sql"),
        include_str!("../migrations/0005_worker_bookkeeping.sql"),
        include_str!("../migrations/0006_worker_proposals.sql"),
        include_str!("../migrations/0007_fixture_uploads.sql"),
        include_str!("../migrations/0008_bounties.sql"),
        include_str!("../migrations/0009_card_contributions.sql"),
        include_str!("../migrations/0010_card_verifications.sql"),
        include_str!("../migrations/0011_browser_sessions.sql"),
        include_str!("../migrations/0012_fit_attempts.sql"),
        include_str!("../migrations/0013_setting_source.sql"),
        include_str!("../migrations/0014_look_listing.sql"),
        include_str!("../migrations/0015_publish_requests.sql"),
        include_str!("../migrations/0016_lut_dependencies.sql"),
        include_str!("../migrations/0017_look_reverts.sql"),
        include_str!("../migrations/0018_look_refit_requests.sql"),
        include_str!("../migrations/0019_send_manifests.sql"),
        include_str!("../migrations/0020_blob_staging.sql"),
        include_str!("../migrations/0021_deferred_monochrome.sql"),
        include_str!("../migrations/0022_manual_catalog.sql"),
        include_str!("../migrations/0023_manual_confirmation_withdrawal.sql"),
        include_str!("../migrations/0024_manual_confirmation_blocked_sends.sql"),
        include_str!("../migrations/0025_manual_confirmation_occurrences.sql"),
        include_str!("../migrations/0026_lut_uploads.sql"),
        include_str!("../migrations/0027_client_errors.sql"),
        include_str!("../migrations/0028_model_qualification.sql"),
        include_str!("../migrations/0029_pending_consumption.sql"),
        include_str!("../migrations/0030_recipe_source_binding.sql"),
        include_str!("../migrations/0031_snapshot_activation.sql"),
        include_str!("../migrations/0032_artifact_fit_diagnostic.sql"),
        include_str!("../migrations/0033_publication_history.sql"),
        include_str!("../migrations/0034_rendered_recipe_evidence.sql"),
        include_str!("../migrations/0035_contribution_moderation.sql"),
        include_str!("../migrations/0036_lut_preview_base.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&pool).await.expect("migration");
    }
    sqlx::query(
        "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
         VALUES ('row-cred', x'01', '{}', 0)",
    )
    .execute(&pool)
    .await
    .expect("credential");
    sqlx::query(
        "INSERT INTO proposals
         (id, credential_id, type, payload, human_summary, evidence, status, created_at)
         VALUES ('row-proposal', 'row-cred', 'lut_look', '{}', 'x', '[]', 'pending', 0)",
    )
    .execute(&pool)
    .await
    .expect("proposal");
    sqlx::query(
        "INSERT INTO moderation_decisions
         (id, proposal_id, moderator_credential, decision, reason, decided_at)
         VALUES ('decision', 'row-proposal', 'row-cred', 'approve', 'before', 7)",
    )
    .execute(&pool)
    .await
    .expect("decision");
    sqlx::query(
        "INSERT INTO lut_uploads
         (proposal_id, sha256, credential_id, file, size, created_at)
         VALUES ('row-proposal', x'abababababababababababababababababababababababababababababababab',
                 'row-cred', 'before.cube', 4096, 9)",
    )
    .execute(&pool)
    .await
    .expect("upload");
    sqlx::raw_sql(include_str!("../migrations/0037_operator_actor.sql"))
        .execute(&pool)
        .await
        .expect("operator actor migration");

    let decision: (String, String, String, i64) = sqlx::query_as(
        "SELECT moderator_credential, decision, reason, decided_at
         FROM moderation_decisions WHERE id = 'decision'",
    )
    .fetch_one(&pool)
    .await
    .expect("decision");
    assert_eq!(
        decision,
        (
            "row-cred".to_owned(),
            "approve".to_owned(),
            "before".to_owned(),
            7
        )
    );
    let upload: (String, Vec<u8>, i64, i64) = sqlx::query_as(
        "SELECT file, sha256, size, created_at FROM lut_uploads WHERE proposal_id = 'row-proposal'",
    )
    .fetch_one(&pool)
    .await
    .expect("upload");
    assert_eq!(upload.0, "before.cube");
    assert_eq!(upload.1, vec![0xab; 32]);
    assert_eq!(upload.2, 4096);
    assert_eq!(upload.3, 9);

    sqlx::query(
        "INSERT INTO moderation_decisions
         (id, proposal_id, moderator_credential, decision, reason, decided_at)
         VALUES ('cli-decision', 'row-proposal', 'cli', 'approve', 'after', 10)",
    )
    .execute(&pool)
    .await
    .expect("cli decision");
    sqlx::query(
        "INSERT INTO proposals
         (id, credential_id, type, payload, human_summary, evidence, status, created_at)
         VALUES ('row-proposal-2', NULL, 'lut_look', '{}', 'x', '[]', 'approved', 0)",
    )
    .execute(&pool)
    .await
    .expect("operator proposal");
    sqlx::query(
        "INSERT INTO lut_uploads
         (proposal_id, sha256, credential_id, file, size, created_at)
         VALUES ('row-proposal-2', x'cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd',
                 NULL, 'after.cube', 1, 10)",
    )
    .execute(&pool)
    .await
    .expect("operator upload");
    let referenced: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM blob_references WHERE hash = ?")
        .bind("cd".repeat(32))
        .fetch_one(&pool)
        .await
        .expect("references");
    assert_eq!(referenced, 1);
}

/// Migration 0064 rebuilds the append-only firmware reference history: every existing row keeps
/// its content, a lost reference gains the previous row's version, and the table stays
/// append-only.
#[tokio::test]
async fn firmware_reference_history_rebuild_keeps_every_row() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory database");
    let migrations = sqlx::migrate!("./migrations");
    for migration in migrations
        .iter()
        .filter(|migration| migration.version <= 63)
    {
        sqlx::raw_sql(&migration.sql)
            .execute(&pool)
            .await
            .expect("earlier migration");
    }
    sqlx::query(
        "INSERT INTO model_subjects (key, kind, body, epoch, native_sim, created_at)
         VALUES ('body_realization:fujifilm/x-t5/1/provia', 'body_realization',
                 'fujifilm/x-t5', 1, 'provia', 0),
                ('body_realization:fujifilm/x-m1/1/provia', 'body_realization',
                 'fujifilm/x-m1', 1, 'provia', 0)",
    )
    .execute(&pool)
    .await
    .expect("subjects");
    sqlx::query(
        "INSERT INTO model_firmware_reference_history
         (subject_key, firmware_version, native_captures, recorded_at, reason)
         VALUES ('body_realization:fujifilm/x-t5/1/provia', '1.00', 4, 1, 'initial_fit'),
                ('body_realization:fujifilm/x-m1/1/provia', '1.10', 2, 2, 'initial_fit'),
                ('body_realization:fujifilm/x-t5/1/provia', '2.00', 8, 3, 'reference_lost')",
    )
    .execute(&pool)
    .await
    .expect("history");
    let content = "SELECT COUNT(*), group_concat(row, ';') FROM (
        SELECT id || '|' || subject_key || '|' || firmware_version || '|' || native_captures
               || '|' || recorded_at || '|' || reason AS row
        FROM model_firmware_reference_history ORDER BY id)";
    let before: (i64, String) = sqlx::query_as(content).fetch_one(&pool).await.unwrap();
    let rebuild = migrations
        .iter()
        .find(|migration| migration.version == 64)
        .expect("migration 64");
    sqlx::raw_sql(&rebuild.sql)
        .execute(&pool)
        .await
        .expect("rebuild");
    let after: (i64, String) = sqlx::query_as(content).fetch_one(&pool).await.unwrap();
    assert_eq!((before.0, after.0), (3, 3));
    assert_eq!(
        <sha2::Sha256 as sha2::Digest>::digest(before.1.as_bytes()),
        <sha2::Sha256 as sha2::Digest>::digest(after.1.as_bytes())
    );
    let previous: Vec<Option<String>> = sqlx::query_scalar(
        "SELECT previous_version FROM model_firmware_reference_history ORDER BY id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(previous, vec![None, None, Some("1.00".to_owned())]);
    assert!(
        sqlx::query("UPDATE model_firmware_reference_history SET native_captures = 9")
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("DELETE FROM model_firmware_reference_history")
            .execute(&pool)
            .await
            .is_err()
    );
}

/// Migration 0065 rebuilds `proposals` for the `epoch_range` kind and `system` origin: every row
/// keeps its content, the child tables still reference it, and the new values are accepted.
#[tokio::test]
async fn proposals_rebuild_keeps_every_row_and_child_reference() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .expect("memory database");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .expect("foreign keys");
    let migrations = sqlx::migrate!("./migrations");
    for migration in migrations
        .iter()
        .filter(|migration| migration.version <= 64)
    {
        sqlx::raw_sql(&migration.sql)
            .execute(&pool)
            .await
            .expect("earlier migration");
    }
    sqlx::query(
        "INSERT INTO credentials (id, credential_id, webauthn_credential, created_at)
         VALUES ('proposer', x'01', '{}', 0)",
    )
    .execute(&pool)
    .await
    .expect("credential");
    sqlx::query(
        "INSERT INTO proposals
         (id, credential_id, origin, type, payload, human_summary, evidence, status, created_at,
          publication, published_version, published_hash, corrected_payload)
         VALUES ('by-credential', 'proposer', 'credential', 'mapping', 'p', 's', '[]', 'approved',
                 1, 'published', 3, 'hash', 'corrected'),
                ('by-worker', NULL, 'worker', 'epoch_split', 'q', 't', '{}', 'pending', 2,
                 NULL, NULL, NULL, NULL)",
    )
    .execute(&pool)
    .await
    .expect("proposals");
    sqlx::query(
        "INSERT INTO moderation_decisions
         (id, proposal_id, moderator_credential, decision, reason, decided_at)
         VALUES ('decision', 'by-credential', 'cli', 'approve', 'ok', 3)",
    )
    .execute(&pool)
    .await
    .expect("decision");
    let content = "SELECT COUNT(*), group_concat(row, ';') FROM (
        SELECT id || '|' || IFNULL(credential_id, '') || '|' || origin || '|' || type || '|'
               || payload || '|' || human_summary || '|' || evidence || '|' || status || '|'
               || created_at || '|' || IFNULL(publication, '') || '|'
               || IFNULL(published_version, '') || '|' || IFNULL(published_hash, '') || '|'
               || IFNULL(corrected_payload, '') AS row
        FROM proposals ORDER BY id)";
    let before: (i64, String) = sqlx::query_as(content).fetch_one(&pool).await.unwrap();
    let rebuild = migrations
        .iter()
        .find(|migration| migration.version == 65)
        .expect("migration 65");
    let mut tx = pool.begin().await.unwrap();
    sqlx::raw_sql(&rebuild.sql)
        .execute(&mut *tx)
        .await
        .expect("rebuild");
    tx.commit().await.expect("deferred foreign keys resolve");
    let after: (i64, String) = sqlx::query_as(content).fetch_one(&pool).await.unwrap();
    assert_eq!((before.0, after.0), (2, 2));
    assert_eq!(
        <sha2::Sha256 as sha2::Digest>::digest(before.1.as_bytes()),
        <sha2::Sha256 as sha2::Digest>::digest(after.1.as_bytes())
    );
    let orphans: Vec<(String,)> = sqlx::query_as("SELECT \"table\" FROM pragma_foreign_key_check")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(orphans.is_empty(), "{orphans:?}");
    sqlx::query(
        "INSERT INTO proposals (id, origin, type, payload, human_summary, status, created_at)
         VALUES ('by-system', 'system', 'epoch_range', 'r', 'u', 'pending', 4)",
    )
    .execute(&pool)
    .await
    .expect("a system range proposal");
    assert!(
        sqlx::query(
            "INSERT INTO moderation_decisions
             (id, proposal_id, moderator_credential, decision, reason, decided_at)
             VALUES ('orphan', 'missing', 'cli', 'approve', 'ok', 5)",
        )
        .execute(&pool)
        .await
        .is_err(),
        "the child table still references proposals"
    );
}
