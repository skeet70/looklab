// SPDX-License-Identifier: AGPL-3.0-or-later

//! Camera bundle revisions publish independently of Look releases.

#![cfg(feature = "integration")]

use std::path::{Path, PathBuf};

use looklab_fit::synth::{LookSelector, SynthConfig, SyntheticDataset, truth_look};
use looklab_model::realization::{ControlValue, decode_crm};
use looklab_publish::{ArtifactEntry, MatchBundle};
use looklab_samples::{SampleSet, encode};
use looklab_schema::{
    BodyRealizationId, ControlEpochId, MatchBundleRevision, ModelSubject, SimKey, WbModeKey,
};
use looklab_server::{ContributionId, CredentialId, model_store};
use looklab_upload::{
    BodyId, ControlEntry, ControlKey, ControlSettings, ManifestMetadata, StepIndex,
};
use looklab_worker::{JobPayload, Worker, WorkerConfig};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const BODY: &str = "fujifilm/x-t5";
const FIRMWARE: &str = "1.50";
const EPOCH: u32 = 1;
const IMAGES: usize = 14;
const SAMPLES: usize = 600;
const DRAIN_JOBS: usize = 64;
const DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2_700);

const TRANSFORM: &str = "format: looklab-transform/1
version: 1
camera_to_xyz:
  - [1.0, 0.0, 0.0]
  - [0.0, 1.0, 0.0]
  - [0.0, 0.0, 1.0]
";

struct Fixture {
    _dir: TempDir,
    worker: Worker,
    site: PathBuf,
}

async fn fixture() -> Fixture {
    let dir = TempDir::new().expect("temp dir");
    let db = dir.path().join("looklab.sqlite3");
    let blobs = dir.path().join("blobs");
    let site = dir.path().join("site/data");
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let transforms = dir.path().join("transforms");
    std::fs::create_dir_all(&transforms).expect("transform dir");
    std::fs::write(transforms.join("fujifilm-x-t5.yaml"), TRANSFORM).expect("transform file");
    let mut config = WorkerConfig::new(&db, &blobs);
    config.data = data;
    config.snapshot_dir = config.data.join("community");
    config.site = site.clone();
    config.transforms = transforms;
    config.sweep_budget = None;
    let worker = Worker::open(config).await.expect("worker");
    Fixture {
        _dir: dir,
        worker,
        site,
    }
}

async fn fork_fixture(source: &Worker) -> Fixture {
    let dir = TempDir::new().expect("temp dir");
    let mut config = source.config().clone();
    config.db = dir.path().join("looklab.sqlite3");
    config.blobs = dir.path().join("blobs");
    config.site = dir.path().join("site/data");
    sqlx::query("VACUUM INTO ?")
        .bind(config.db.to_str().expect("fixture DB path"))
        .execute(source.pool())
        .await
        .expect("copy the seeded database");
    std::fs::create_dir(&config.blobs).expect("fixture blobs");
    for entry in std::fs::read_dir(&source.config().blobs).expect("source blobs") {
        let entry = entry.expect("source artifact");
        if entry.file_type().expect("artifact type").is_file() {
            std::fs::copy(entry.path(), config.blobs.join(entry.file_name()))
                .expect("copy source artifact");
        }
    }
    let site = config.site.clone();
    let worker = Worker::open(config).await.expect("forked worker");
    Fixture {
        _dir: dir,
        worker,
        site,
    }
}

async fn add_credential(worker: &Worker, tier: &str, reputation: f64) -> CredentialId {
    let id = CredentialId::try_from(
        uuid::Uuid::from_u128(0x3000_0000_0000_0000_0000_0000_0000_0001).to_string(),
    )
    .expect("credential id");
    sqlx::query(
        "INSERT INTO credentials
         (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
         VALUES (?, ?, '{}', ?, '[]', ?, 0, 'active')",
    )
    .bind(id.as_str())
    .bind(id.as_str().as_bytes())
    .bind(tier)
    .bind(reputation)
    .execute(worker.pool())
    .await
    .expect("credential");
    id
}

fn metadata(index: usize, ordinal: u128) -> ManifestMetadata {
    ManifestMetadata {
        make: Some("Fujifilm".to_owned()),
        model: Some("X-T5".to_owned()),
        firmware: Some(FIRMWARE.to_owned()),
        lens_model: Some("XF 35mm F1.4 R".to_owned()),
        focal_length_mm: Some(35.0),
        iso: Some(200),
        shutter_seconds: Some(1.0 / (index as f64 + 1.0 + 100.0 * ordinal as f64)),
        aperture_f_number: Some(2.0),
        exposure_compensation_ev: Some(0.0),
        as_shot_wb: None,
        capture_month: None,
        software: Some("looklab-test".to_owned()),
        render_tag: None,
        render_tag_malformed: false,
        look: Some(looklab_upload::LookSettings {
            white_balance: Some(looklab_upload::Tagged {
                raw: 0x0002,
                value: Some(looklab_upload::WhiteBalanceMode::Daylight),
            }),
            ..Default::default()
        }),
    }
}

fn identity_camera_blob(dataset: &SyntheticDataset, index: usize) -> Vec<u8> {
    let samples = &dataset.images[index].samples;
    let in_rgb: Vec<[f32; 3]> = dataset.points[index]
        .iter()
        .map(|xyz| [xyz.x as f32, xyz.y as f32, xyz.z as f32])
        .collect();
    let set = SampleSet::new(
        samples.header().clone(),
        in_rgb,
        samples.out_rgb().to_vec(),
        samples.density_w().to_vec(),
        samples.flags().to_vec(),
    )
    .expect("sample set");
    encode(&set).expect("encode")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn color_settings(step: StepIndex) -> String {
    let settings = ControlSettings::new(vec![ControlEntry::reproduced(
        ControlKey::new("color").expect("color control"),
        step,
    )])
    .expect("color settings");
    serde_json::to_string(&settings).expect("wire settings")
}

async fn add_contribution(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    ordinal: u128,
    sim: &str,
    color: StepIndex,
) {
    let id = ContributionId::try_from(
        uuid::Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0000 + ordinal).to_string(),
    )
    .expect("contribution id");
    sqlx::query(
        "INSERT INTO contributions
         (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac, intent,
          target_look_id, card, body_id, firmware_version, sim_key, settings, status, created_at)
         VALUES (?, ?, x'00', x'00', 'pow', 'library', NULL, 'native',
                 NULL, NULL, ?, ?, ?, ?, 'pending', 100)",
    )
    .bind(id.as_str())
    .bind(credential.as_str())
    .bind(BODY)
    .bind(FIRMWARE)
    .bind(sim)
    .bind(color_settings(color))
    .execute(worker.pool())
    .await
    .expect("contribution");
    for &index in indices {
        let bytes = identity_camera_blob(dataset, index);
        let digest = Sha256::digest(&bytes);
        let hash: [u8; 32] = digest.into();
        std::fs::write(worker.config().blobs.join(hex(&hash)), &bytes).expect("blob file");
        sqlx::query(
            "INSERT INTO blobs (hash, ref_count) VALUES (?, 1)
             ON CONFLICT(hash) DO UPDATE SET ref_count = ref_count + 1",
        )
        .bind(hash.as_slice())
        .execute(worker.pool())
        .await
        .expect("blob row");
        let image_id = uuid::Uuid::from_u128(
            0x2000_0000_0000_0000_0000_0000_0000_0000 + (ordinal << 8) + index as u128,
        )
        .to_string();
        let meta = serde_json::to_string(&metadata(index, ordinal)).expect("metadata");
        sqlx::query(
            "INSERT INTO contribution_images
             (id, contribution_id, samples_hash, n_samples, meta, rerender_group, status)
             VALUES (?, ?, ?, ?, ?, NULL, 'pending')",
        )
        .bind(&image_id)
        .bind(id.as_str())
        .bind(hash.as_slice())
        .bind(i64::try_from(dataset.images[index].samples.n()).expect("n"))
        .bind(meta)
        .execute(worker.pool())
        .await
        .expect("image");
    }
}

async fn add_recipe_contribution(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    ordinal: u128,
    sim: &str,
    target: &str,
) {
    let id = ContributionId::try_from(
        uuid::Uuid::from_u128(0x1000_0000_0000_0000_0000_0000_0000_0000 + ordinal).to_string(),
    )
    .expect("contribution id");
    sqlx::query(
        "INSERT INTO contributions
         (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac, intent,
          target_look_id, card, body_id, firmware_version, sim_key, settings, status, created_at)
         VALUES (?, ?, x'00', x'00', 'pow', 'library', NULL, 'recipe',
                 ?, NULL, ?, ?, ?, ?, 'pending', 100)",
    )
    .bind(id.as_str())
    .bind(credential.as_str())
    .bind(target)
    .bind(BODY)
    .bind(FIRMWARE)
    .bind(sim)
    .bind(color_settings(StepIndex::new(2)))
    .execute(worker.pool())
    .await
    .expect("contribution");
    for &index in indices {
        let bytes = identity_camera_blob(dataset, index);
        let digest = Sha256::digest(&bytes);
        let hash: [u8; 32] = digest.into();
        std::fs::write(worker.config().blobs.join(hex(&hash)), &bytes).expect("blob file");
        sqlx::query(
            "INSERT INTO blobs (hash, ref_count) VALUES (?, 1)
             ON CONFLICT(hash) DO UPDATE SET ref_count = ref_count + 1",
        )
        .bind(hash.as_slice())
        .execute(worker.pool())
        .await
        .expect("blob row");
        let image_id = uuid::Uuid::from_u128(
            0x2000_0000_0000_0000_0000_0000_0000_0000 + (ordinal << 8) + index as u128,
        )
        .to_string();
        let meta = serde_json::to_string(&metadata(index, ordinal)).expect("metadata");
        sqlx::query(
            "INSERT INTO contribution_images
             (id, contribution_id, samples_hash, n_samples, meta, rerender_group, status)
             VALUES (?, ?, ?, ?, ?, NULL, 'pending')",
        )
        .bind(&image_id)
        .bind(id.as_str())
        .bind(hash.as_slice())
        .bind(i64::try_from(dataset.images[index].samples.n()).expect("n"))
        .bind(meta)
        .execute(worker.pool())
        .await
        .expect("image");
    }
}

async fn bundle_failure_state(worker: &Worker) -> String {
    let jobs: Vec<(String, String, i64)> =
        sqlx::query_as("SELECT kind, status, attempts FROM jobs ORDER BY created_at, id")
            .fetch_all(worker.pool())
            .await
            .unwrap_or_default();
    let holds: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT subject_key, status, diagnostics FROM model_fit_holds ORDER BY subject_key",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let revisions: Vec<(String, String, String, String, String, i64)> = sqlx::query_as(
        "SELECT subject_key, status, numerical, release_gates, family, target_version
         FROM model_realization_revisions ORDER BY subject_key, version",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let heads: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT family, head_version, source_limited FROM model_family_heads ORDER BY family",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let eligibility: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.target, s.status
         FROM model_target_eligibility_current c
         JOIN model_target_eligibility_snapshots s ON s.id = c.snapshot_id
         ORDER BY c.target",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let pool_state: Vec<(String, String)> = sqlx::query_as(
        "SELECT subject_key, fingerprint FROM model_pool_state ORDER BY subject_key",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let artifacts: Vec<(String, String)> = sqlx::query_as(
        "SELECT owner_id, role FROM model_artifact_bindings
         WHERE owner_kind = 'realization_revision' ORDER BY owner_id, role",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let bundles: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM model_bundle_revisions")
        .fetch_one(worker.pool())
        .await
        .unwrap_or_default();
    format!(
        "jobs={jobs:?}\nholds={holds:?}\nrevisions={revisions:?}\nartifacts={artifacts:?}\nheads={heads:?}\neligibility={eligibility:?}\npool_state={pool_state:?}\nbundles={bundles}"
    )
}

async fn run_jobs(worker: &Worker, phase: &str) {
    let started = std::time::Instant::now();
    match worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
    {
        Ok(completed) => {
            eprintln!(
                "{phase}: drained {completed} jobs in {:?}",
                started.elapsed()
            );
        }
        Err(error) => panic!("{phase}: {error}\n{}", bundle_failure_state(worker).await),
    }
}

async fn enqueue_refit(worker: &Worker) {
    worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: vec![BodyId::new(BODY).expect("body")],
            },
            looklab_worker::clock::now_unix(),
        )
        .await
        .expect("enqueue refit");
}

fn fixture_config(seed: u64) -> SynthConfig {
    SynthConfig {
        seed,
        images: IMAGES,
        samples_per_image: SAMPLES,
        exposure_sd: 0.0,
        hint_sd: 0.0,
        ..SynthConfig::default()
    }
}

fn datasets() -> (SyntheticDataset, SyntheticDataset) {
    let classic = looklab_fit::synth::dataset(&fixture_config(21));
    let truth = truth_look(33);
    let provia = looklab_fit::synth::dataset_with(
        &fixture_config(33),
        &truth,
        &LookSelector::Single(&truth),
    );
    (classic, provia)
}

fn bundle_dirs(site: &Path) -> Vec<PathBuf> {
    let root = site
        .join("data/bundles/fujifilm/x-t5")
        .join(EPOCH.to_string());
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.join("manifest.json").is_file())
        .collect();
    dirs.sort();
    dirs
}

fn verify_revision(dir: &Path) -> MatchBundleRevision {
    let bytes = std::fs::read(dir.join("manifest.json")).expect("manifest");
    let text = String::from_utf8(bytes.clone()).expect("utf-8");
    let manifest = MatchBundleRevision::parse_manifest(&text, 0).expect("manifest json");
    let digest = hex(&Sha256::digest(&bytes));
    assert_eq!(manifest.id.to_hex(), digest);
    assert_eq!(manifest.manifest_hash.to_hex(), digest);
    let artifacts: Vec<ArtifactEntry> =
        serde_json::from_slice(&std::fs::read(dir.join("artifacts.json")).expect("artifacts"))
            .expect("artifacts json");
    for entry in &artifacts {
        let file = std::fs::read(dir.join(entry.name.as_str())).expect("artifact file");
        assert_eq!(entry.bytes, file.len() as u64, "{}", entry.name);
        assert_eq!(entry.sha256, looklab_publish::ArtifactHash::of(&file));
    }
    for required in [
        "body.yaml",
        "transform.yaml",
        "body_params.json",
        "gauge.json",
    ] {
        assert!(
            artifacts
                .iter()
                .any(|entry| entry.name.as_str() == required),
            "{required}"
        );
    }
    let body_params = artifacts
        .iter()
        .find(|entry| entry.name.as_str() == "body_params.json")
        .expect("body params entry");
    let body_params_bytes = std::fs::read(dir.join("body_params.json")).expect("body params bytes");
    let params: looklab_schema::MatchParams =
        serde_json::from_slice(&body_params_bytes).expect("match params json");
    assert_eq!(params.stage, looklab_schema::MatchStage::Published);
    let daylight = WbModeKey::new("Daylight").expect("physical daylight mode");
    assert!(
        params.wb.iter().any(|offset| offset.mode == daylight),
        "published parameters omit the observed physical WB mode"
    );
    let body_params_hash = looklab_publish::ArtifactHash::of(&body_params_bytes);
    assert_eq!(body_params.sha256, body_params_hash);
    for sim in &manifest.sims {
        let params = sim.realization_params.expect("realization params pin");
        assert_eq!(
            sim.body_params.as_ref().map(|hash| hash.to_hex()),
            Some(body_params_hash.as_str().to_owned())
        );
        assert!(
            artifacts
                .iter()
                .any(|entry| entry.name.as_str() == params.to_hex()),
            "sim {} realization params",
            sim.native_sim
        );
    }
    manifest
}

fn verify_params(dir: &Path) {
    let bytes = std::fs::read(dir.join("manifest.json")).expect("manifest");
    let manifest =
        MatchBundleRevision::parse_manifest(&String::from_utf8(bytes).expect("utf-8"), 0)
            .expect("manifest json");
    for sim in &manifest.sims {
        let hash = sim.realization_params.expect("realization params pin");
        let params: looklab_schema::MatchRealizationParams = serde_json::from_slice(
            &std::fs::read(dir.join(hash.to_hex())).expect("realization params"),
        )
        .expect("realization params json");
        assert_eq!(params.family, sim.family_version);
        assert_eq!(
            looklab_schema::RealizationRevisionId::for_version(&params.realization),
            sim.realization
        );
    }
}

#[tokio::test]
async fn camera_bundles_publish_independently_of_target_releases() {
    let fixture = fixture().await;
    let (classic, provia) = datasets();
    let credential = seed_camera(&fixture.worker, &classic, &provia).await;
    let worker = &fixture.worker;
    enqueue_refit(worker).await;
    run_jobs(worker, "initial fit").await;
    worker
        .enqueue(&JobPayload::PublishSite, 0)
        .await
        .expect("enqueue publish");
    run_jobs(worker, "initial publication").await;

    let dirs = bundle_dirs(&fixture.site);
    assert!(
        !dirs.is_empty(),
        "an accepted realization must publish an independent camera bundle\n{}",
        bundle_failure_state(worker).await
    );
    let first_ids: std::collections::BTreeSet<String> = dirs
        .iter()
        .filter_map(|dir| {
            dir.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    let manifests: Vec<MatchBundleRevision> = dirs.iter().map(|dir| verify_revision(dir)).collect();
    let heads_before: Vec<(String, i64)> =
        sqlx::query_as("SELECT family, head_version FROM model_family_heads ORDER BY family")
            .fetch_all(worker.pool())
            .await
            .expect("heads");
    let versions_before: Vec<(String, i64, String)> =
        sqlx::query_as("SELECT look, version, status FROM look_versions ORDER BY look, version")
            .fetch_all(worker.pool())
            .await
            .expect("versions");
    assert!(
        !heads_before.is_empty(),
        "the first fit must establish a canonical family target"
    );
    assert!(
        manifests
            .iter()
            .flat_map(|manifest| &manifest.sims)
            .all(|sim| sim.realization_params.is_some())
    );
    for dir in &dirs {
        verify_params(dir);
    }

    add_recipe_contribution(
        worker,
        &credential,
        &classic,
        &[8, 9, 10, 11],
        6,
        "classic_chrome",
        "classic-chrome",
    )
    .await;
    let classic_sim = SimKey::new("classic_chrome").expect("classic chrome");
    let classic_subject = ModelSubject::BodyRealization {
        realization: BodyRealizationId {
            body: BodyId::new(BODY).expect("body"),
            epoch: ControlEpochId::new(EPOCH),
            native_sim: classic_sim.clone(),
        },
    }
    .key();
    enqueue_refit(worker).await;
    run_jobs(worker, "recipe refit").await;
    for _ in 1..worker.config().max_consecutive_nonconverged {
        let mut conn = worker.pool().acquire().await.expect("connection");
        if model_store::fit_attempt(&mut conn, &classic_subject)
            .await
            .expect("recipe fit attempt")
            .is_none()
        {
            break;
        }
        drop(conn);
        enqueue_refit(worker).await;
        run_jobs(worker, "recipe checkpoint").await;
    }
    worker
        .enqueue(&JobPayload::PublishSite, 0)
        .await
        .expect("enqueue second publish");
    run_jobs(worker, "updated publication").await;

    let second = bundle_dirs(&fixture.site);
    let second_ids: std::collections::BTreeSet<String> = second
        .iter()
        .filter_map(|dir| {
            dir.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        })
        .collect();
    assert_ne!(
        second_ids, first_ids,
        "new camera evidence must publish a new bundle revision"
    );
    assert!(
        first_ids.iter().all(|id| second_ids.contains(id)),
        "old bundle revisions must remain resolvable"
    );
    let color = ControlKey::new("color").expect("color control");
    let mut includes_recipe_color = false;
    for id in second_ids.difference(&first_ids) {
        let dir = second
            .iter()
            .find(|dir| dir.file_name().is_some_and(|name| name == id.as_str()))
            .expect("new bundle dir");
        let manifest = verify_revision(dir);
        for sim in manifest
            .sims
            .iter()
            .filter(|sim| sim.native_sim == classic_sim)
        {
            let bytes =
                std::fs::read(dir.join(sim.control_response.to_hex())).expect("control response");
            let crm = decode_crm(&bytes).expect("control response model");
            includes_recipe_color |= crm
                .support
                .observed(&color)
                .is_some_and(|support| support.observed.contains(&ControlValue::Step(2)));
        }
        verify_params(dir);
    }
    assert!(
        includes_recipe_color,
        "a new bundle must include the Classic Chrome recipe's color setting\n{}",
        bundle_failure_state(worker).await
    );
    let heads_after: Vec<(String, i64)> =
        sqlx::query_as("SELECT family, head_version FROM model_family_heads ORDER BY family")
            .fetch_all(worker.pool())
            .await
            .expect("heads");
    let versions_after: Vec<(String, i64, String)> =
        sqlx::query_as("SELECT look, version, status FROM look_versions ORDER BY look, version")
            .fetch_all(worker.pool())
            .await
            .expect("versions");
    assert_eq!(
        heads_after, heads_before,
        "camera update must not replace the family target"
    );
    assert_eq!(
        versions_after, versions_before,
        "camera update must not create a target release"
    );

    let legacy = MatchBundle::new(
        looklab_schema::BodyId::new(BODY).expect("body"),
        EPOCH,
        Vec::new(),
        Vec::new(),
    )
    .expect("v1 bundle");
    let decoded = MatchBundle::decode(&legacy.to_json().expect("json")).expect("v1 decode");
    assert_eq!(decoded.format, looklab_publish::MatchBundleFormat::V1);
}

async fn seed_camera(
    worker: &Worker,
    classic: &SyntheticDataset,
    provia: &SyntheticDataset,
) -> CredentialId {
    let credential = add_credential(worker, "seeder", 1.0).await;
    for (data, images, ordinal, sim, color) in [
        (classic, &[0, 1, 2, 3][..], 1, "classic_chrome", 0),
        (provia, &[0, 1, 2, 3][..], 2, "provia", 0),
        (classic, &[4, 6][..], 5, "classic_chrome", 1),
        (provia, &[4, 5][..], 3, "provia", 1),
    ] {
        add_contribution(
            worker,
            &credential,
            data,
            images,
            ordinal,
            sim,
            StepIndex::new(color),
        )
        .await;
    }
    credential
}

async fn fit_artifacts(worker: &Worker) -> Vec<(looklab_schema::ArtifactRole, Vec<u8>)> {
    use looklab_schema::BodyStateStage;
    let subject = ModelSubject::BodyRealization {
        realization: BodyRealizationId {
            body: BodyId::new(BODY).expect("body"),
            epoch: ControlEpochId::new(EPOCH),
            native_sim: SimKey::new("classic_chrome").expect("classic chrome"),
        },
    }
    .key();
    let mut conn = worker.pool().acquire().await.expect("connection");
    let mut revisions = model_store::realization_revisions(&mut conn, Some(&subject))
        .await
        .expect("revisions");
    revisions.sort_by_key(|revision| std::cmp::Reverse(revision.version));
    let mut found_native = false;
    let mut found_published = false;
    let mut artifacts = Vec::new();
    for revision in revisions {
        let body = model_store::body_state(
            &mut conn,
            &revision.subject.body,
            revision.body_state_version,
        )
        .await
        .expect("body state")
        .expect("pinned body state");
        let found = match body.stage {
            BodyStateStage::Native => &mut found_native,
            BodyStateStage::Published => &mut found_published,
        };
        if std::mem::replace(found, true) {
            continue;
        }
        assert_eq!(
            revision.estimator,
            model_store::RealizationEstimator::ComponentJoint
        );
        for binding in [
            body.pins.input_transform,
            body.pins.body_params,
            body.pins.gauge,
        ] {
            let bytes = std::fs::read(worker.config().blobs.join(binding.sha256.to_hex()))
                .expect("pinned body state bytes");
            artifacts.push((binding.role, bytes));
        }
        for binding in
            model_store::artifacts(&mut conn, "realization_revision", revision.id.as_str())
                .await
                .expect("revision artifacts")
        {
            let bytes = std::fs::read(worker.config().blobs.join(binding.sha256.to_hex()))
                .expect("realization artifact bytes");
            artifacts.push((binding.role, bytes));
        }
        if found_native && found_published {
            break;
        }
    }
    assert!(found_native && found_published, "both stages persisted");
    let color = ControlKey::new("color").expect("color control");
    assert!(
        artifacts.iter().any(|(role, bytes)| {
            *role == looklab_schema::ArtifactRole::ControlResponse
                && decode_crm(bytes)
                    .expect("fitted control response")
                    .support
                    .observed(&color)
                    .is_some_and(|support| support.observed.contains(&ControlValue::Step(2)))
        }),
        "the persisted recipe stage did not fit the new setting"
    );
    artifacts
}

async fn family_versions(worker: &Worker) -> Vec<i64> {
    sqlx::query_scalar("SELECT head_version FROM model_family_heads ORDER BY family")
        .fetch_all(worker.pool())
        .await
        .expect("family versions")
}

fn bundle_files(site: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
    bundle_dirs(site)
        .into_iter()
        .flat_map(|dir| {
            std::fs::read_dir(dir)
                .expect("bundle directory")
                .map(|file| {
                    let path = file.expect("bundle artifact").path();
                    let bytes = std::fs::read(&path).expect("bundle artifact bytes");
                    (
                        path.strip_prefix(site).expect("bundle path").to_owned(),
                        bytes,
                    )
                })
        })
        .collect()
}

#[tokio::test]
async fn component_recipe_refresh_matches_cold_artifacts_and_invalidates_native_changes() {
    let truth = looklab_model::Look::colorimetric();
    let dataset = |seed| {
        looklab_fit::synth::dataset_with(
            &SynthConfig {
                samples_per_image: 120,
                noise_ucs: 0.0,
                wb_sd: 0.0,
                ..fixture_config(seed)
            },
            &truth,
            &LookSelector::Single(&truth),
        )
    };
    let (classic, provia) = (dataset(21), dataset(33));
    let memoized = fixture().await;
    let worker = &memoized.worker;
    let credential = seed_camera(worker, &classic, &provia).await;
    enqueue_refit(worker).await;
    run_jobs(worker, "seed without new recipe").await;
    assert_eq!(family_versions(worker).await, [1, 1]);
    let cold = fork_fixture(worker).await;
    let seeded_memos = sqlx::query("UPDATE model_component_native_stages SET recorded_at = 0")
        .execute(worker.pool())
        .await
        .expect("mark native-stage memo")
        .rows_affected();
    assert_eq!(seeded_memos, 1);
    sqlx::query("DELETE FROM model_component_native_stages")
        .execute(cold.worker.pool())
        .await
        .expect("discard native-stage memo");

    for worker in [worker, &cold.worker] {
        add_recipe_contribution(
            worker,
            &credential,
            &classic,
            &[8, 9, 10, 11],
            6,
            "classic_chrome",
            "classic-chrome",
        )
        .await;
        enqueue_refit(worker).await;
    }
    run_jobs(worker, "R2 recipe-only refit").await;
    run_jobs(&cold.worker, "R1 cold fallback at the same pins").await;
    assert_eq!(family_versions(worker).await, [1, 1]);
    assert_eq!(family_versions(&cold.worker).await, [1, 1]);
    let memo_recorded_at: i64 =
        sqlx::query_scalar("SELECT recorded_at FROM model_component_native_stages")
            .fetch_one(worker.pool())
            .await
            .expect("reused memo timestamp");
    assert_eq!(
        memo_recorded_at, 0,
        "R2 must reuse rather than record a new native stage"
    );
    let r2 = fit_artifacts(worker).await;
    let r1 = fit_artifacts(&cold.worker).await;
    assert_eq!(r2.len(), r1.len());
    for ((role, r2), (cold_role, r1)) in r2.iter().zip(&r1) {
        assert_eq!(role, cold_role);
        assert!(r2 == r1, "{role:?} differs between R2 and R1");
    }
    for worker in [worker, &cold.worker] {
        worker
            .enqueue(&JobPayload::PublishSite, 0)
            .await
            .expect("enqueue publish");
        run_jobs(worker, "publish same-pin recipe result").await;
    }
    let published = bundle_files(&memoized.site);
    assert!(
        !published.is_empty(),
        "the fitted revisions must reach the site"
    );
    assert!(
        published == bundle_files(&cold.site),
        "R2 and R1 published different bundles"
    );

    add_contribution(
        worker,
        &credential,
        &classic,
        &[0, 1],
        7,
        "classic_chrome",
        StepIndex::new(0),
    )
    .await;
    add_recipe_contribution(
        worker,
        &credential,
        &classic,
        &[10, 11],
        8,
        "classic_chrome",
        "classic-chrome",
    )
    .await;
    enqueue_refit(worker).await;
    run_jobs(worker, "R1 after native and recipe arrivals").await;
    assert_eq!(family_versions(worker).await, [2, 2]);

    let mut config = worker.config().clone();
    config.sweep_budget = Some(1.0);
    let changed = Worker::open(config)
        .await
        .expect("worker with changed fit budget");
    add_recipe_contribution(
        &changed,
        &credential,
        &classic,
        &[8, 9],
        9,
        "classic_chrome",
        "classic-chrome",
    )
    .await;
    enqueue_refit(&changed).await;
    run_jobs(&changed, "R1 after fit budget change and recipe arrival").await;
    assert_eq!(family_versions(&changed).await, [2, 2]);
    let mut conn = changed.pool().acquire().await.expect("connection");
    for family in ["classic-chrome", "provia"] {
        let family = looklab_schema::LookId::new(family).expect("family ID");
        assert!(
            model_store::fit_attempt(&mut conn, &looklab_schema::SubjectKey::for_family(&family))
                .await
                .expect("native fit attempt")
                .is_some(),
            "a changed native work budget must run the full component fit for {family}"
        );
    }
}

#[tokio::test]
async fn an_unfitted_body_publishes_no_bundle_and_no_target_release() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    worker
        .enqueue(&JobPayload::PublishSite, 0)
        .await
        .expect("enqueue publish");
    run_jobs(worker, "unfitted publication").await;

    assert!(bundle_dirs(&fixture.site).is_empty());
    let versions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM look_versions")
        .fetch_one(worker.pool())
        .await
        .expect("versions");
    assert_eq!(versions, 0, "no target release without a fitted body state");
}
