// SPDX-License-Identifier: AGPL-3.0-or-later

use std::path::Path;
#[cfg(feature = "integration")]
use std::path::PathBuf;

#[cfg(feature = "integration")]
use looklab_export::card::{CardStatus, read_card};
#[cfg(feature = "integration")]
use looklab_fit::synth::LookSelector;
use looklab_fit::synth::{SynthConfig, SyntheticDataset};
#[cfg(feature = "integration")]
use looklab_model::LookDocument;
#[cfg(feature = "integration")]
use looklab_publish::{ArtifactName, CARD_ARTIFACT, SiteIndex, VersionManifest, verify_artifact};
use looklab_samples::{SampleSet, encode};
#[cfg(feature = "integration")]
use looklab_server::admin::Restoration;
use looklab_server::{ContributionId, CredentialId};
#[cfg(feature = "integration")]
use looklab_upload::CardDeclaration;
use looklab_upload::{BodyId, ContributionKind, LookSlug, ManifestMetadata, RenderTag};
use looklab_worker::db::ContributionIntent;
#[cfg(feature = "integration")]
use looklab_worker::db::{ContributionStatus, ImageOutcome};
use looklab_worker::{JobPayload, Worker, WorkerConfig};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

const BODY: &str = "fujifilm/x-t5";
const NO_PINNED_TRANSFORM: &str = "fujifilm/test-no-pinned-transform";
const LOOK: &str = "classic-chrome";
const FAMILY_SUBJECT: &str = "shared_family:classic-chrome";
const FIRMWARE: &str = "1.50";
const SIM: &str = "classic_chrome";

/// Jobs one fixture queue may run before it must settle.
const DRAIN_JOBS: usize = 64;
/// Wall-clock cap for one drain; a single fixture refit can take over 25 minutes.
const DRAIN_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2700);

struct Fixture {
    _dir: Option<TempDir>,
    worker: Worker,
    #[cfg(feature = "integration")]
    site: PathBuf,
}

const TRANSFORM: &str = "format: looklab-transform/1
version: 1
camera_to_xyz:
  - [1.0, 0.0, 0.0]
  - [0.0, 1.0, 0.0]
  - [0.0, 0.0, 1.0]
";

async fn fixture() -> Fixture {
    fixture_with(true, |_| {}).await
}

async fn fixture_with(write_transform: bool, configure: impl FnOnce(&mut WorkerConfig)) -> Fixture {
    let dir = TempDir::new().expect("temp dir");
    let db = dir.path().join("looklab.sqlite3");
    let blobs = dir.path().join("blobs");
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let transforms = dir.path().join("transforms");
    std::fs::create_dir_all(&transforms).expect("transform dir");
    if write_transform {
        std::fs::write(transforms.join("fujifilm-x-t5.yaml"), TRANSFORM).expect("transform file");
    }
    let mut config = WorkerConfig::new(&db, &blobs);
    config.data = data;
    config.snapshot_dir = dir.path().join("community");
    config.site = dir.path().join("site/data");
    config.transforms = transforms;
    config.fit_threads = looklab_fit::FitThreads::new(
        config
            .fit_threads
            .get()
            .min(std::num::NonZeroUsize::new(2).unwrap()),
    );
    configure(&mut config);
    let worker = Worker::open(config).await.expect("worker");
    if std::env::var_os("LOOKLAB_KEEP_FIXTURE").is_some() {
        eprintln!("fixture kept at {}", dir.path().display());
        std::mem::forget(dir);
        return Fixture {
            _dir: None,
            #[cfg(feature = "integration")]
            site: worker.config().site.clone(),
            worker,
        };
    }
    Fixture {
        _dir: Some(dir),
        #[cfg(feature = "integration")]
        site: worker.config().site.clone(),
        worker,
    }
}

#[cfg(feature = "integration")]
async fn fork_fixture(source: &Fixture) -> Fixture {
    let dir = TempDir::new().expect("fork directory");
    let mut config = source.worker.config().clone();
    config.db = dir.path().join("looklab.sqlite3");
    config.blobs = dir.path().join("blobs");
    config.site = dir.path().join("site/data");
    sqlx::query("VACUUM INTO ?")
        .bind(config.db.to_str().expect("fork database path"))
        .execute(source.worker.pool())
        .await
        .expect("fork database");
    std::fs::create_dir(&config.blobs).expect("fork blob directory");
    for entry in std::fs::read_dir(&source.worker.config().blobs).expect("source blobs") {
        let entry = entry.expect("source blob entry");
        if entry.file_type().expect("blob entry type").is_file() {
            std::fs::copy(entry.path(), config.blobs.join(entry.file_name())).expect("fork blob");
        }
    }
    let site = config.site.clone();
    Fixture {
        _dir: Some(dir),
        worker: Worker::open(config).await.expect("fork worker"),
        site,
    }
}

fn add_body_without_pinned_transform(config: &mut WorkerConfig) {
    let data = config.transforms.with_file_name("data");
    let bodies = data.join("bodies");
    std::fs::create_dir_all(&bodies).unwrap();
    for (from, to, skip) in [
        (config.data.clone(), data.clone(), "bodies"),
        (config.data.join("bodies"), bodies.clone(), ""),
    ] {
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() != skip {
                std::os::unix::fs::symlink(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    }
    for suffix in [".yaml", ".body.yaml"] {
        let source =
            std::fs::read_to_string(bodies.join(format!("fujifilm-x-s10{suffix}"))).unwrap();
        let stem = NO_PINNED_TRANSFORM.replace('/', "-");
        std::fs::write(
            bodies.join(format!("{stem}{suffix}")),
            source.replace("fujifilm/x-s10", NO_PINNED_TRANSFORM),
        )
        .unwrap();
    }
    config.data = data;
}

async fn add_credential(worker: &Worker, tier: &str, reputation: f64) -> CredentialId {
    insert_credential(worker, CredentialId::new(), tier, reputation).await
}

async fn insert_credential(
    worker: &Worker,
    id: CredentialId,
    tier: &str,
    reputation: f64,
) -> CredentialId {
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

fn metadata(index: usize) -> ManifestMetadata {
    ManifestMetadata {
        make: Some("Fujifilm".to_owned()),
        model: Some("X-T5".to_owned()),
        firmware: Some(FIRMWARE.to_owned()),
        lens_model: Some("XF 35mm F1.4 R".to_owned()),
        focal_length_mm: Some(35.0),
        iso: Some(200),
        shutter_seconds: Some(1.0 / (index as f64 + 1.0)),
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

fn blob_for(dataset: &SyntheticDataset, index: usize) -> Vec<u8> {
    let samples = &dataset.images[index].samples;
    let nuisance = dataset.nuisances[index];
    let gain = libm::exp2(nuisance.exposure);
    let inverse_gains = [
        libm::exp(-nuisance.wb_log_r) / gain,
        1.0 / gain,
        libm::exp(-nuisance.wb_log_b) / gain,
    ];
    let in_rgb: Vec<[f32; 3]> = dataset.points[index]
        .iter()
        .map(|xyz| {
            [
                (xyz.x * inverse_gains[0]) as f32,
                (xyz.y * inverse_gains[1]) as f32,
                (xyz.z * inverse_gains[2]) as f32,
            ]
        })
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

#[cfg(feature = "integration")]
/// A mislabel no per-image nuisance can absorb.
fn mislabelled_look(truth: &looklab_model::Look) -> looklab_model::Look {
    let mut look = looklab_fit::synth::perturbed_look(truth);
    for value in &mut look.tint.a {
        *value += 6.0;
    }
    for value in &mut look.color.g.volume {
        *value += 0.35;
    }
    for value in &mut look.color.r.volume {
        *value += 20.0;
    }
    look
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[allow(clippy::too_many_arguments)]
async fn add_contribution_with(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    created_at: i64,
    kind: ContributionKind,
    intent: ContributionIntent,
    target_look: Option<&str>,
    settings: &str,
) -> (ContributionId, Vec<String>) {
    insert_contribution(
        worker,
        credential,
        dataset,
        indices,
        created_at,
        kind,
        intent,
        target_look,
        settings,
        None,
        None,
    )
    .await
}

#[cfg(feature = "integration")]
async fn add_card_contribution(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    created_at: i64,
    declaration: &CardDeclaration,
) -> (ContributionId, Vec<String>) {
    let card = serde_json::to_string(declaration).expect("card declaration");
    let tag = match declaration {
        CardDeclaration::Tagged(tag) => Some(tag),
        CardDeclaration::UserDeclared { .. } => None,
    };
    insert_contribution(
        worker,
        credential,
        dataset,
        indices,
        created_at,
        ContributionKind::Rerender,
        ContributionIntent::Card,
        None,
        "[]",
        Some(&card),
        tag,
    )
    .await
}

/// The `contributions.kind` column text for a client-claimed kind.
fn kind_column(kind: ContributionKind) -> &'static str {
    match kind {
        ContributionKind::Library => "library",
        ContributionKind::Rerender => "rerender",
        ContributionKind::Pattern => "pattern",
        ContributionKind::Gradient => "gradient",
        ContributionKind::Chart => "chart",
    }
}

#[allow(clippy::too_many_arguments)]
async fn insert_contribution(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    created_at: i64,
    kind: ContributionKind,
    intent: ContributionIntent,
    target_look: Option<&str>,
    settings: &str,
    card: Option<&str>,
    render_tag: Option<&RenderTag>,
) -> (ContributionId, Vec<String>) {
    insert_contribution_for(
        worker,
        credential,
        dataset,
        indices,
        created_at,
        kind,
        intent,
        target_look,
        settings,
        card,
        render_tag,
        BODY,
        SIM,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn insert_contribution_for(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    created_at: i64,
    kind: ContributionKind,
    intent: ContributionIntent,
    target_look: Option<&str>,
    settings: &str,
    card: Option<&str>,
    render_tag: Option<&RenderTag>,
    body: &str,
    sim: &str,
) -> (ContributionId, Vec<String>) {
    let id = ContributionId::new();
    sqlx::query(
        "INSERT INTO contributions
         (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac, intent,
          target_look_id, card, body_id, firmware_version, sim_key, settings, status, created_at)
         VALUES (?, ?, x'00', x'00', 'pow', ?, NULL, ?, ?, ?, ?, ?, ?, ?, 'pending', ?)",
    )
    .bind(id.as_str())
    .bind(credential.as_str())
    .bind(kind_column(kind))
    .bind(intent.as_str())
    .bind(target_look)
    .bind(card)
    .bind(body)
    .bind(FIRMWARE)
    .bind(sim)
    .bind(settings)
    .bind(created_at)
    .execute(worker.pool())
    .await
    .expect("contribution");

    let mut images = Vec::new();
    for &index in indices {
        let bytes = blob_for(dataset, index);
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
        let image_id = uuid::Uuid::new_v4().to_string();
        let mut meta = metadata(index);
        meta.render_tag = render_tag.cloned();
        let meta = serde_json::to_string(&meta).expect("metadata");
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
        images.push(image_id);
    }
    (id, images)
}

async fn add_contribution(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    created_at: i64,
) -> (ContributionId, Vec<String>) {
    add_contribution_with(
        worker,
        credential,
        dataset,
        indices,
        created_at,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        "[]",
    )
    .await
}

/// A native upload that states every look-affecting control at its default, as
/// qualified evidence must.
#[cfg(feature = "integration")]
async fn add_reference_contribution(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    created_at: i64,
) -> (ContributionId, Vec<String>) {
    add_contribution_with(
        worker,
        credential,
        dataset,
        indices,
        created_at,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        REFERENCE_SETTINGS,
    )
    .await
}

async fn add_contribution_for_body(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    indices: &[usize],
    created_at: i64,
    body: &str,
    sim: &str,
) -> (ContributionId, Vec<String>) {
    insert_contribution_for(
        worker,
        credential,
        dataset,
        indices,
        created_at,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        "[]",
        None,
        None,
        body,
        sim,
    )
    .await
}

/// Inserts a contribution whose image statuses follow the server's intake
/// classification, as `POST /api/upload` writes them.
async fn insert_intake_contribution(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    images: &[(usize, ManifestMetadata)],
    created_at: i64,
) -> (ContributionId, Vec<(String, String, Option<String>)>) {
    let id = ContributionId::new();
    sqlx::query(
        "INSERT INTO contributions
         (id, credential_id, batch_manifest_hash, session_token_hash, pow, kind, serial_hmac, intent,
          target_look_id, card, body_id, firmware_version, sim_key, settings, status, created_at)
         VALUES (?, ?, x'00', x'00', 'pow', 'library', NULL, 'native', NULL, NULL, ?, ?, ?, '[]',
                 'pending', ?)",
    )
    .bind(id.as_str())
    .bind(credential.as_str())
    .bind(BODY)
    .bind(FIRMWARE)
    .bind(SIM)
    .bind(created_at)
    .execute(worker.pool())
    .await
    .expect("contribution");

    let mut rows = Vec::new();
    for (index, meta) in images {
        let disposition = looklab_server::intake::Disposition::of(meta);
        let status = if disposition.excluded() {
            "quarantined"
        } else {
            "pending"
        };
        let reason = disposition.reason();
        let bytes = blob_for(dataset, *index);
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
        let image_id = uuid::Uuid::new_v4().to_string();
        let meta = serde_json::to_string(meta).expect("metadata");
        sqlx::query(
            "INSERT INTO contribution_images
             (id, contribution_id, samples_hash, n_samples, meta, rerender_group, status,
              status_reason)
             VALUES (?, ?, ?, ?, ?, NULL, ?, ?)",
        )
        .bind(&image_id)
        .bind(id.as_str())
        .bind(hash.as_slice())
        .bind(i64::try_from(dataset.images[*index].samples.n()).expect("n"))
        .bind(meta)
        .bind(status)
        .bind(reason.as_deref())
        .execute(worker.pool())
        .await
        .expect("image");
        rows.push((image_id, status.to_owned(), reason));
    }
    (id, rows)
}

async fn image_field(worker: &Worker, id: &str, column: &str) -> Option<String> {
    let sql = format!("SELECT {column} FROM contribution_images WHERE id = ?");
    sqlx::query_scalar::<_, Option<String>>(&sql)
        .bind(id)
        .fetch_one(worker.pool())
        .await
        .expect("image field")
}

#[cfg(feature = "integration")]
async fn run_consistency(worker: &Worker, contribution: &ContributionId) {
    worker
        .enqueue(
            &JobPayload::ConsistencyScore {
                contribution_id: contribution.clone(),
            },
            0,
        )
        .await
        .expect("enqueue consistency");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("consistency");
}

#[cfg(feature = "integration")]
fn realization_subject() -> looklab_schema::SubjectKey {
    looklab_schema::ModelSubject::BodyRealization {
        realization: looklab_schema::BodyRealizationId {
            body: looklab_schema::BodyId::new(BODY).expect("body"),
            epoch: looklab_schema::ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new(SIM).expect("sim"),
        },
    }
    .key()
}

/// The realization's diagnostic verdicts by image.
#[cfg(feature = "integration")]
async fn diagnostic_verdicts(
    worker: &Worker,
) -> std::collections::BTreeMap<String, looklab_server::model_store::DiagnosticVerdict> {
    let mut conn = worker.pool().acquire().await.expect("connection");
    looklab_server::model_store::diagnostic_image_stats(&mut conn, &realization_subject())
        .await
        .expect("diagnostic stats")
        .into_iter()
        .map(|stat| (stat.image.as_str().to_owned(), stat.verdict))
        .collect()
}

/// The verdicts the realization's current qualified selections hold, by image.
#[cfg(feature = "integration")]
async fn qualified_verdicts(
    worker: &Worker,
) -> std::collections::BTreeMap<String, looklab_server::model_store::DiagnosticVerdict> {
    use looklab_server::model_store;
    let subject = realization_subject();
    let mut conn = worker.pool().acquire().await.expect("connection");
    let mut verdicts = std::collections::BTreeMap::new();
    for projection in model_store::current_projections(
        &mut conn,
        &subject,
        looklab_schema::ProjectionUse::QualifiedMatch,
    )
    .await
    .expect("projections")
    {
        let Some(candidate) = projection.selected_candidate else {
            continue;
        };
        for stat in model_store::qualified_image_stats(
            &mut conn,
            &subject,
            &candidate,
            &projection.scope_key,
        )
        .await
        .expect("qualified stats")
        {
            verdicts.insert(stat.image.as_str().to_owned(), stat.verdict);
        }
    }
    verdicts
}

async fn count(worker: &Worker, sql: &str) -> i64 {
    let value = sqlx::query_scalar(sql)
        .fetch_one(worker.pool())
        .await
        .expect("count");
    if std::env::var_os("LOOKLAB_DUMP_STATE").is_some() {
        dump_state(worker, sql).await;
    }
    value
}

#[derive(serde::Deserialize)]
struct PersistedArtifact {
    name: String,
    sha256: String,
}

/// Prints the persisted state a missing release can hinge on.
async fn dump_state(worker: &Worker, at: &str) {
    let versions: Vec<(i64, String)> =
        sqlx::query_as("SELECT version, status FROM look_versions WHERE look = ? ORDER BY version")
            .bind(LOOK)
            .fetch_all(worker.pool())
            .await
            .unwrap_or_default();
    let manifests: Vec<i64> = sqlx::query_scalar(
        "SELECT v.version FROM look_versions v
         JOIN version_manifests m ON m.look_version_id = v.id
         WHERE v.look = ? ORDER BY v.version",
    )
    .bind(LOOK)
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let attempts: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT states, consecutive, updated_at FROM model_fit_attempts WHERE subject_key = ?",
    )
    .bind(FAMILY_SUBJECT)
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let holds: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT consecutive, status, diagnostics FROM model_fit_holds WHERE subject_key = ?",
    )
    .bind(FAMILY_SUBJECT)
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let gates: Vec<(i64, String)> =
        sqlx::query_as("SELECT version, status FROM gate_failures WHERE look = ? ORDER BY version")
            .bind(LOOK)
            .fetch_all(worker.pool())
            .await
            .unwrap_or_default();
    let jobs: Vec<(String, String, i64, i64)> = sqlx::query_as(
        "SELECT kind, status, attempts, run_after FROM jobs ORDER BY created_at, id",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let publication: Option<(i64, i64, i64)> =
        sqlx::query_as("SELECT generation, published, attempted FROM publication WHERE id = 1")
            .fetch_optional(worker.pool())
            .await
            .unwrap_or_default();
    let applied: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM release_reputation_applied WHERE look = ?")
            .bind(LOOK)
            .fetch_one(worker.pool())
            .await
            .unwrap_or_default();
    let scores: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recipe_scores")
        .fetch_one(worker.pool())
        .await
        .unwrap_or_default();
    let params: Vec<(i64, String, String)> = sqlx::query_as(
        "SELECT revision.target_version, revision.body, state.stage
         FROM model_realization_revisions revision
         JOIN model_body_states state
           ON state.body = revision.body AND state.version = revision.body_state_version
         WHERE revision.family = ? AND revision.status = 'candidate'
         ORDER BY revision.target_version, revision.body, state.stage",
    )
    .bind(LOOK)
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    let pool_state: Vec<(String, String)> =
        sqlx::query_as("SELECT body, fingerprint FROM look_pool_state WHERE look = ?")
            .bind(LOOK)
            .fetch_all(worker.pool())
            .await
            .unwrap_or_default();
    let statuses: Vec<(String, i64)> =
        sqlx::query_as("SELECT status, COUNT(*) FROM contribution_images GROUP BY status")
            .fetch_all(worker.pool())
            .await
            .unwrap_or_default();
    eprintln!("--- worker state at {at}");
    eprintln!("look_versions {versions:?}");
    eprintln!("manifests {manifests:?}");
    for (states, consecutive, updated_at) in &attempts {
        let parsed: std::collections::BTreeMap<String, serde_json::Value> =
            serde_json::from_str(states).unwrap_or_default();
        for (body, state) in parsed {
            let state = match state {
                serde_json::Value::String(text) => {
                    serde_json::from_str(&text).unwrap_or(serde_json::Value::Null)
                }
                other => other,
            };
            eprintln!(
                "main fit {body}: stage {:?}, sweep {:?}, converged {:?} (attempt {consecutive}, updated {updated_at})",
                state.get("stage").and_then(serde_json::Value::as_u64),
                state.get("sweep").and_then(serde_json::Value::as_u64),
                state.get("converged").and_then(serde_json::Value::as_bool),
            );
        }
    }
    if attempts.is_empty() {
        eprintln!("main fit: no pending attempt (the last native fit converged, or none ran)");
    }
    eprintln!("fit_holds {holds:?}");
    eprintln!("gate_failures {gates:?}");
    eprintln!("jobs {jobs:?}");
    eprintln!("publication {publication:?}");
    let release_rows: Vec<(i64, String)> = sqlx::query_as(
        "SELECT v.version, m.artifacts FROM look_versions v
         JOIN version_manifests m ON m.look_version_id = v.id
         WHERE v.look = ? ORDER BY v.version",
    )
    .bind(LOOK)
    .fetch_all(worker.pool())
    .await
    .unwrap_or_default();
    for (version, artifacts) in release_rows {
        let Ok(refs) = serde_json::from_str::<Vec<PersistedArtifact>>(&artifacts) else {
            continue;
        };
        let Some(artifact) = refs
            .iter()
            .find(|artifact| artifact.name == looklab_publish::RELEASE_ARTIFACT)
        else {
            continue;
        };
        let Ok(bytes) = std::fs::read(worker.config().blobs.join(&artifact.sha256)) else {
            continue;
        };
        let Ok(release) = serde_json::from_slice::<looklab_worker::ReleaseRecord>(&bytes) else {
            continue;
        };
        eprintln!(
            "reference {version}: converged {}, gate passed {}, anchor {}, gauge {:.3}",
            release.converged,
            release.gate.as_ref().is_some_and(|gate| gate.passed),
            release.anchor,
            release.gauge
        );
    }
    eprintln!("reputation rows {applied}; recipe scores {scores}; body params {params:?}");
    eprintln!("pool state {pool_state:?}; image statuses {statuses:?}");
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn duplicates_are_merged_and_a_mislabelled_upload_is_quarantined() {
    use looklab_server::model_store::DiagnosticVerdict;

    let fixture = fixture().await;
    let worker = &fixture.worker;
    let config = SynthConfig {
        seed: 21,
        images: 8,
        samples_per_image: 128,
        ..SynthConfig::default()
    };
    let truth = looklab_fit::synth::truth_look(config.seed);
    let other = mislabelled_look(&truth);
    let dataset = looklab_fit::synth::dataset_with(
        &config,
        &truth,
        &LookSelector::Replace {
            image: 3,
            look: &other,
        },
    );
    let plain = looklab_fit::synth::dataset(&config);
    assert_ne!(
        plain.images[3].samples.out_rgb(),
        dataset.images[3].samples.out_rgb(),
        "the selector did not perturb image 3"
    );
    let credential = add_credential(worker, "new", 0.5).await;
    let (_, images) = add_contribution(
        worker,
        &credential,
        &dataset,
        &[0, 1, 2, 3, 4, 5, 6, 7],
        100,
    )
    .await;
    let (duplicate, duplicate_images) =
        add_contribution(worker, &credential, &dataset, &[4], 200).await;
    let other = add_credential(worker, "new", 0.5).await;
    let (shared, shared_images) = add_contribution(worker, &other, &dataset, &[4], 300).await;
    for id in [&duplicate, &shared] {
        sqlx::query("UPDATE contributions SET serial_hmac = ? WHERE id = ?")
            .bind([7_u8; 32].to_vec())
            .bind(id.as_str())
            .execute(worker.pool())
            .await
            .expect("serial link");
    }

    worker
        .enqueue(&JobPayload::HonestDuplicateMerge, 0)
        .await
        .expect("enqueue merge");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("merge job");
    assert_eq!(
        image_field(worker, &duplicate_images[0], "duplicate_of").await,
        Some(images[4].clone())
    );
    assert_eq!(
        image_field(worker, &shared_images[0], "duplicate_of").await,
        Some(images[4].clone())
    );

    run_consistency(worker, &duplicate).await;

    assert_eq!(
        image_field(worker, &duplicate_images[0], "duplicate_of").await,
        Some(images[4].clone())
    );
    assert_eq!(
        image_field(worker, &shared_images[0], "duplicate_of").await,
        Some(images[4].clone())
    );
    // No realization is qualified.
    let diagnostic = diagnostic_verdicts(worker).await;
    assert_eq!(
        diagnostic.get(&images[3]),
        Some(&DiagnosticVerdict::Quarantined)
    );
    assert_eq!(
        diagnostic.get(&images[0]),
        Some(&DiagnosticVerdict::Accepted)
    );
    assert!(qualified_verdicts(worker).await.is_empty());
    for image in [&images[0], &images[3]] {
        assert_eq!(
            image_field(worker, image, "status").await.as_deref(),
            Some("pending")
        );
    }
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn nightly_refit_publishes_a_manifest_and_a_verifiable_site() {
    let fixture = fixture_with(true, add_body_without_pinned_transform).await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    set_capture_months(worker, &images, 3).await;
    add_contribution_for_body(
        worker,
        &credential,
        &dataset,
        &[0],
        100,
        NO_PINNED_TRANSFORM,
        "provia",
    )
    .await;

    worker
        .enqueue(&JobPayload::NightlyRefit { bodies: Vec::new() }, 0)
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("jobs");

    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'provia'"
        )
        .await,
        0,
        "an uncalibrated body must not publish a fit"
    );

    let versions = count(
        worker,
        "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome' AND status = 'published'",
    )
    .await;
    assert_eq!(versions, 1);
    let manifests = count(
        worker,
        "SELECT COUNT(*) FROM version_manifests m JOIN look_versions v ON v.id = m.look_version_id
     WHERE v.look = 'classic-chrome' AND v.version = 1",
    )
    .await;
    assert_eq!(manifests, 1);
    let releases = count(
        worker,
        "SELECT COUNT(*) FROM audit_log WHERE type = 'release_manifest'",
    )
    .await;
    assert_eq!(releases, 1);

    let index_bytes = std::fs::read(fixture.site.join("data/index.json")).expect("index");
    let root = std::fs::read_to_string(fixture.site.join("site-root.txt")).expect("site root");
    let digest = hex(&Sha256::digest(&index_bytes));
    assert_eq!(root.trim(), digest);
    let index: SiteIndex = serde_json::from_slice(&index_bytes).expect("site index");
    let ready = index
        .bodies
        .iter()
        .find(|body| body.id.as_str() == BODY)
        .expect("calibrated body indexed");
    assert_eq!(
        ready.preparation.readiness,
        looklab_publish::PreparationReadiness::Ready
    );
    let uncalibrated = index
        .bodies
        .iter()
        .find(|body| body.id.as_str() == NO_PINNED_TRANSFORM)
        .expect("uncalibrated body catalogued");
    assert_eq!(
        uncalibrated.preparation.readiness,
        looklab_publish::PreparationReadiness::Unavailable
    );
    assert_eq!(
        uncalibrated.preparation.blocker,
        Some(looklab_publish::PreparationBlocker::InputTransformMissing)
    );
    let look = index
        .looks
        .iter()
        .find(|look| look.slug.as_str() == LOOK)
        .expect("look indexed");
    assert_eq!(look.versions.len(), 1);
    assert_eq!(look.versions[0].version.as_str(), "1.0.0");
    assert!(
        look.versions[0].card_eligible,
        "a publishable target with a manifested card is card-eligible without a realization"
    );

    let manifest_bytes = std::fs::read(
        fixture
            .site
            .join("data/looks/classic-chrome/1.0.0/manifest.json"),
    )
    .expect("manifest");
    let manifest: VersionManifest = serde_json::from_slice(&manifest_bytes).expect("manifest");
    let converged = manifest
        .gate_summary
        .checks
        .iter()
        .find(|check| check.name == "converged")
        .expect("converged check");
    assert_eq!(converged.passed, read_release(&fixture, 1).converged);
    let artifact = manifest
        .artifacts
        .iter()
        .find(|artifact| artifact.name.as_str() == "look.looklab")
        .expect("look artifact");
    let bytes = std::fs::read(
        fixture
            .site
            .join("data/looks/classic-chrome/1.0.0/look.looklab"),
    )
    .expect("look bytes");
    verify_artifact(
        &manifest,
        &ArtifactName::new("look.looklab").expect("name"),
        &bytes,
    )
    .expect("artifact hash");
    assert_eq!(artifact.bytes, bytes.len() as u64);
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn a_revert_republishes_the_target_and_the_refit_drops_the_rejected_contribution() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 8,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let honest = holdout_fixture_credential(worker).await;
    let attacker = insert_credential(
        worker,
        CredentialId::try_from("00000000-0000-4000-8000-000000000003".to_owned()).unwrap(),
        "new",
        0.5,
    )
    .await;
    let (_, honest_images) =
        add_contribution(worker, &honest, &dataset, &[0, 1, 2, 3, 4, 5, 6, 7], 100).await;
    set_capture_months(worker, &honest_images, 3).await;

    worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: vec![looklab_upload::BodyId::new(BODY).expect("body")],
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("initial refit");
    let (attacker_contribution, rejected_images) =
        add_contribution(worker, &attacker, &dataset, &[4, 5, 6, 7], 200).await;
    set_capture_months(worker, &rejected_images, 8).await;
    let (attacker_good, retained_images) =
        add_contribution(worker, &attacker, &dataset, &[0, 1], 210).await;
    set_capture_months(worker, &retained_images, 8).await;

    let body = looklab_upload::BodyId::new(BODY).expect("body");
    let look = looklab_upload::LookSlug::try_from(LOOK.to_owned()).expect("look");
    let before = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools")
    .pop()
    .expect("pool");
    assert!(
        before
            .images
            .iter()
            .any(|image| image.credential.id == attacker)
    );

    let reverted = looklab_server::admin::revert(
        worker.pool(),
        &worker.config().blobs,
        looklab_trust::Actor::Cli,
        &look,
        1,
        std::slice::from_ref(&attacker_contribution),
        "attacker contribution",
    )
    .await
    .expect("revert");
    assert_eq!(reverted.new_version, 2);
    assert_eq!(reverted.restoration, Restoration::Current);

    let target: String = sqlx::query_scalar(
        "SELECT m.artifacts FROM version_manifests m
         JOIN look_versions v ON v.id = m.look_version_id
         WHERE v.look = ? AND v.version = 1",
    )
    .bind(LOOK)
    .fetch_one(worker.pool())
    .await
    .expect("target manifest");
    let republished: String = sqlx::query_scalar(
        "SELECT m.artifacts FROM version_manifests m
         JOIN look_versions v ON v.id = m.look_version_id
         WHERE v.look = ? AND v.version = 2",
    )
    .bind(LOOK)
    .fetch_one(worker.pool())
    .await
    .expect("republished manifest");
    let target_artifacts: Vec<PersistedArtifact> =
        serde_json::from_str(&target).expect("target artifacts");
    let republished_artifacts: Vec<PersistedArtifact> =
        serde_json::from_str(&republished).expect("republished artifacts");
    assert_eq!(
        target_artifacts
            .iter()
            .map(|artifact| artifact.name.as_str())
            .collect::<Vec<_>>(),
        republished_artifacts
            .iter()
            .map(|artifact| artifact.name.as_str())
            .collect::<Vec<_>>()
    );
    assert_ne!(republished, target);
    let v2_look = republished_artifacts
        .iter()
        .find(|artifact| artifact.name == looklab_publish::DOCUMENT_ARTIFACT)
        .expect("look artifact");
    let document = LookDocument::decode(
        &std::fs::read(worker.config().blobs.join(&v2_look.sha256)).expect("look bytes"),
    )
    .expect("document");
    assert_eq!(document.file.look.version.as_str(), "2.0.0");
    let v2_card = republished_artifacts
        .iter()
        .find(|artifact| artifact.name == CARD_ARTIFACT)
        .expect("card artifact");
    let card =
        read_card(&std::fs::read(worker.config().blobs.join(&v2_card.sha256)).expect("card bytes"))
            .expect("card");
    assert_eq!(card.meta().version.as_str(), "2.0.0");
    let v2_release = republished_artifacts
        .iter()
        .find(|artifact| artifact.name == "release.json")
        .expect("release artifact");
    let v2_release: serde_json::Value = serde_json::from_slice(
        &std::fs::read(worker.config().blobs.join(&v2_release.sha256)).expect("release bytes"),
    )
    .expect("release json");
    let v1_release = target_artifacts
        .iter()
        .find(|artifact| artifact.name == "release.json")
        .expect("target release");
    let v1_release: serde_json::Value = serde_json::from_slice(
        &std::fs::read(worker.config().blobs.join(&v1_release.sha256)).expect("target release"),
    )
    .expect("target release json");
    assert_eq!(v2_release["version"], 2);
    assert_eq!(v2_release["anchor"], 1);
    assert_eq!(
        v2_release["gated_since_anchor"],
        v1_release["gated_since_anchor"]
    );

    let after = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools")
    .pop()
    .expect("pool");
    assert!(
        after
            .images
            .iter()
            .all(|image| image.contribution.id != attacker_contribution)
    );
    assert!(
        after
            .images
            .iter()
            .any(|image| image.contribution.id == attacker_good)
    );
    assert!(
        after
            .images
            .iter()
            .any(|image| image.credential.id == honest)
    );

    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("revert refit");
    let refit_status: String = sqlx::query_scalar(
        "SELECT status FROM jobs WHERE kind = 'revert_refit' ORDER BY created_at DESC LIMIT 1",
    )
    .fetch_one(worker.pool())
    .await
    .expect("revert refit job");
    assert_eq!(refit_status, "done");
    let released: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM look_versions
         WHERE look = ? AND version = 3 AND status = 'published'",
    )
    .bind(LOOK)
    .fetch_one(worker.pool())
    .await
    .expect("forced release");
    let held: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM gate_failures WHERE look = ? AND version = 3")
            .bind(LOOK)
            .fetch_one(worker.pool())
            .await
            .expect("forced gate");
    assert_eq!(released, 1, "the clean refit must publish");
    assert_eq!(held, 0, "the clean refit must pass the release gates");
    pinned_body_params(worker, looklab_schema::TargetVersion::new(3).unwrap()).await;
    let pending: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM look_refit_requests")
        .fetch_one(worker.pool())
        .await
        .expect("refit request");
    assert_eq!(pending, 0);

    let target_after: String = sqlx::query_scalar(
        "SELECT m.artifacts FROM version_manifests m
         JOIN look_versions v ON v.id = m.look_version_id
         WHERE v.look = ? AND v.version = 1",
    )
    .bind(LOOK)
    .fetch_one(worker.pool())
    .await
    .expect("target manifest after refit");
    assert_eq!(target_after, target);
    let exclusions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM contribution_rejections WHERE contribution_id = ?",
    )
    .bind(attacker_contribution.as_str())
    .fetch_one(worker.pool())
    .await
    .expect("rejection row");
    assert_eq!(exclusions, 1);
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn gate_failure_holds_the_candidate_and_opens_a_moderation_item() {
    use looklab_schema::{BodyStateStage, MatchParams, MatchStage, Sha256Hex};
    use looklab_server::model_store::{self, RealizationStage};

    let fixture = fixture().await;
    let worker = &fixture.worker;
    let first = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (first_id, images) =
        add_contribution(worker, &credential, &first, &[0, 1, 2, 3], 100).await;
    set_capture_months(worker, &images, 3).await;
    let bodies = looklab_server::body_schema::Bodies::load(
        &worker.config().data.join("bodies"),
        &worker.config().snapshot_dir,
    )
    .unwrap();
    let reference = looklab_server::admin::GaugeReference {
        body: BodyId::new(BODY).unwrap(),
        exposure_mode: looklab_schema::ExposureModeKey::new("dr100").unwrap(),
        wb_mode: looklab_schema::WbModeKey::new("Daylight").unwrap(),
    };
    looklab_server::admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        None,
        None,
        "Establish the component reference before the first release",
    )
    .await
    .unwrap();
    worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: vec![looklab_upload::BodyId::new(BODY).expect("body")],
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("first release");
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));

    // Restore the predecessor's historical representation before calibration pins
    // and scoped native endpoints existed. Keep its native body state available
    // to the legacy gauge lookup for the subsequently approved re-anchor.
    let native = pinned_body_params(worker, looklab_schema::TargetVersion::new(1).unwrap())
        .await
        .into_iter()
        .find(|pin| pin.stage == RealizationStage::Native)
        .unwrap();
    let now = looklab_worker::clock::now_unix();
    let mut tx = model_store::begin_immediate(worker.pool()).await.unwrap();
    let revision = model_store::realization_revision(&mut tx, &native.revision)
        .await
        .unwrap()
        .unwrap();
    let mut state = model_store::body_state(&mut tx, &reference.body, revision.body_state_version)
        .await
        .unwrap()
        .unwrap();
    let mut params: MatchParams = serde_json::from_slice(
        &std::fs::read(
            worker
                .config()
                .blobs
                .join(state.pins.body_params.sha256.to_hex()),
        )
        .unwrap(),
    )
    .unwrap();
    params.stage = MatchStage::Native;
    let bytes = serde_json::to_vec(&params).unwrap();
    let hash = Sha256Hex::from_bytes(Sha256::digest(&bytes).into());
    std::fs::write(worker.config().blobs.join(hash.to_hex()), bytes).unwrap();
    let snapshot = model_store::observe_dependency_snapshot(&mut tx, &state.dependencies, now)
        .await
        .unwrap();
    state.stage = BodyStateStage::Native;
    state.version = model_store::reserve_body_state(&mut tx, &reference.body, state.stage, now)
        .await
        .unwrap();
    state.pins.body_params.sha256 = hash;
    model_store::insert_body_state(&mut tx, &state, &snapshot, now)
        .await
        .unwrap();
    let triggers: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' AND name IN (
            'model_family_calibration_pins_no_delete', 'model_realization_revisions_no_update')",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(triggers.len(), 2);
    for (name, _) in &triggers {
        sqlx::raw_sql(&format!("DROP TRIGGER {name}"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::query(
        "DELETE FROM model_family_native_endpoints WHERE family = ? AND target_version = 1",
    )
    .bind(LOOK)
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "DELETE FROM model_family_calibration_pins WHERE family = ? AND target_version = 1",
    )
    .bind(LOOK)
    .execute(&mut *tx)
    .await
    .unwrap();
    let legacy = sqlx::query(
        "UPDATE model_realization_revisions SET estimator = 'component_joint', body_state_version = ?
         WHERE id = ? AND estimator = 'family_update'",
    )
    .bind(i64::from(state.version.get()))
    .bind(native.revision.as_str())
    .execute(&mut *tx)
    .await
    .unwrap();
    assert_eq!(legacy.rows_affected(), 1);
    for (_, sql) in &triggers {
        sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();

    sqlx::query("UPDATE contributions SET status = 'withdrawn' WHERE id = ?")
        .bind(first_id.as_str())
        .execute(worker.pool())
        .await
        .expect("withdraw");

    let truth = looklab_fit::synth::truth_look(21);
    let replacement = looklab_fit::synth::perturbed_look(&truth);
    let second = looklab_fit::synth::dataset_with(
        &SynthConfig {
            seed: 33,
            images: 4,
            samples_per_image: 200,
            ..SynthConfig::default()
        },
        &replacement,
        &LookSelector::Single(&replacement),
    );
    let (_, images) = add_contribution(worker, &credential, &second, &[0, 1, 2, 3], 300).await;
    set_capture_months(worker, &images, 4).await;
    note_native_fixture_arrival(worker).await;
    let designation = looklab_server::admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        Some(
            &[looklab_upload::LookSlug::new("astia").unwrap()]
                .into_iter()
                .collect(),
        ),
        None,
        "Approve the Astia numerical-source change",
    )
    .await
    .unwrap();

    worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: vec![looklab_upload::BodyId::new(BODY).expect("body")],
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("second release attempt");

    let report: String = sqlx::query_scalar(
        "SELECT report FROM gate_failures
         WHERE look = ? AND status = 'pending' AND version = 2
           AND json_extract(report, '$.gauge_designation.designation') = ?",
    )
    .bind(LOOK)
    .bind(designation.id.get())
    .fetch_one(worker.pool())
    .await
    .expect("pending gate failure");
    let payload: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(
        payload["gauge_designation"]["designation"],
        designation.id.get()
    );
    assert!(payload["gauge_designation"]["reanchor"].is_null());
    let report: looklab_trust::gates::GateReport =
        serde_json::from_str(&report).expect("gate report");
    assert_eq!(report.kind, looklab_trust::gates::GateKind::Release);
    assert!(!report.drift_previous.over_ceiling.is_empty(), "{report:?}");
    assert!(!report.drift_previous.pass, "{report:?}");
    let published = count(
        worker,
        "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome' AND version = 2",
    )
    .await;
    assert_eq!(published, 0);
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));

    let job_count = count(
        worker,
        "SELECT COUNT(*) FROM jobs WHERE kind = 'family_update'",
    )
    .await;
    let failure_count = count(worker, "SELECT COUNT(*) FROM gate_failures").await;
    assert_eq!(failure_count, 1);
    refit(worker).await;
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM jobs WHERE kind = 'family_update'"
        )
        .await,
        job_count,
    );
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM gate_failures").await,
        failure_count
    );

    let approved = looklab_server::admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        Some(&[LookSlug::new(LOOK).unwrap()].into_iter().collect()),
        None,
        "Approve the Classic Chrome numerical-source change after reviewing drift",
    )
    .await
    .unwrap();
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    let release = read_release(&fixture, 2);
    assert_eq!(release.anchor, 2);
    let used = release.gauge_designation.expect("designated release");
    assert_eq!(used.designation, approved.id);
    let reanchor = used.reanchor.expect("approved family re-anchored");
    assert_eq!(reanchor.previous_version, 1);
    assert_eq!(reanchor.reference, reference);

    let reapproved = looklab_server::admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        Some(&[LookSlug::new(LOOK).unwrap()].into_iter().collect()),
        None,
        "Approve a separate same-reference re-anchor",
    )
    .await
    .unwrap();
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(3));
    let release = read_release(&fixture, 3);
    assert_eq!(release.anchor, 3);
    let used = release.gauge_designation.unwrap();
    assert_eq!(used.designation, reapproved.id);
    assert_eq!(used.reanchor.unwrap().previous_version, 2);
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn widening_designation_scope_reanchors_only_the_added_family_on_the_current_calibration() {
    use looklab_server::{admin, model_store};
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 14,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let ids = fixture_image_ids(14);
    let (_, chrome) = add_contribution(
        worker,
        &credential,
        &dataset,
        &[0, 1, 2, 3, 4, 5, 6, 7],
        100,
    )
    .await;
    set_capture_months(worker, &chrome, 3).await;
    assign_image_ids(worker, &chrome, &ids[..8]).await;
    let (_, provia) = add_contribution_for_body(
        worker,
        &credential,
        &dataset,
        &[9, 10, 11, 12],
        100,
        BODY,
        "provia",
    )
    .await;
    set_capture_months(worker, &provia, 4).await;
    assign_image_ids(worker, &provia, &ids[8..12]).await;
    let bodies = looklab_server::body_schema::Bodies::load(
        &worker.config().data.join("bodies"),
        &worker.config().snapshot_dir,
    )
    .unwrap();
    let reference = admin::GaugeReference {
        body: BodyId::new(BODY).unwrap(),
        exposure_mode: looklab_schema::ExposureModeKey::new("dr100").unwrap(),
        wb_mode: looklab_schema::WbModeKey::new("Daylight").unwrap(),
    };
    admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        None,
        None,
        "Set reference",
    )
    .await
    .unwrap();
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    assert_eq!(family_head_version(worker, "provia").await, Some(1));
    let calibration: String = sqlx::query_scalar(
        "SELECT calibration_id FROM model_family_calibration_pins WHERE family = ? AND target_version = 1",
    )
    .bind(LOOK)
    .fetch_one(worker.pool())
    .await
    .unwrap();
    let calibration_jobs = count(
        worker,
        "SELECT COUNT(*) FROM jobs WHERE kind = 'calibration_release'",
    )
    .await;
    let scope = |families: &[&str]| {
        families
            .iter()
            .map(|family| LookSlug::new(family).unwrap())
            .collect()
    };
    admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        Some(&scope(&[])),
        None,
        "Limit re-anchor scope",
    )
    .await
    .unwrap();
    let chrome_approval = admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        Some(&scope(&[LOOK])),
        None,
        "Approve Classic Chrome",
    )
    .await
    .unwrap();
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    assert_eq!(read_release(&fixture, 2).anchor, 2);
    assert_eq!(family_head_version(worker, "provia").await, Some(1));
    const PROVIA_JOBS: &str = "SELECT COUNT(*) FROM jobs WHERE kind = 'family_update'
        AND json_extract(payload, '$.family') = 'provia' AND json_extract(payload, '$.calibration') = ?";
    let prior_jobs: i64 = sqlx::query_scalar(PROVIA_JOBS)
        .bind(&calibration)
        .fetch_one(worker.pool())
        .await
        .unwrap();
    let widened = admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        Some(&scope(&[LOOK, "provia"])),
        Some(chrome_approval.id),
        "Approve Provia",
    )
    .await
    .unwrap();
    // A new generation of the previously re-anchored family must not re-anchor it again.
    let mut conn = worker.pool().acquire().await.unwrap();
    model_store::note_evidence_arrival(
        &mut conn,
        &looklab_schema::SubjectKey::for_family(&looklab_schema::LookId::new(LOOK).unwrap()),
        100,
    )
    .await
    .unwrap();
    drop(conn);
    refit(worker).await;
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM jobs WHERE kind = 'calibration_release'"
        )
        .await,
        calibration_jobs
    );
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    assert_eq!(family_head_version(worker, "provia").await, Some(2));
    let provia_pin: String = sqlx::query_scalar("SELECT calibration_id FROM model_family_calibration_pins WHERE family = 'provia' AND target_version = 2")
        .fetch_one(worker.pool()).await.unwrap();
    assert_eq!(provia_pin, calibration);
    let queued: i64 = sqlx::query_scalar(PROVIA_JOBS)
        .bind(&calibration)
        .fetch_one(worker.pool())
        .await
        .unwrap();
    assert!(queued > prior_jobs);
    let reanchored: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM audit_log WHERE type = 're_anchor' AND json_extract(payload, '$.look') = 'provia' AND json_extract(payload, '$.version') = 2 AND json_extract(payload, '$.gauge_designation') = ?)")
        .bind(widened.id.get()).fetch_one(worker.pool()).await.unwrap();
    assert!(reanchored);

    let narrowed = admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        Some(&scope(&["provia"])),
        Some(widened.id),
        "Remove Classic Chrome from scope",
    )
    .await
    .unwrap();
    let readded = admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        Some(&scope(&[LOOK, "provia"])),
        Some(narrowed.id),
        "Approve another Classic Chrome re-anchor",
    )
    .await
    .unwrap();
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(3));
    assert_eq!(family_head_version(worker, "provia").await, Some(2));
    let release = read_release(&fixture, 3);
    assert_eq!(release.anchor, 3);
    let used = release.gauge_designation.unwrap();
    assert_eq!(used.designation, readded.id);
    assert_eq!(used.reanchor.unwrap().previous_version, 2);
    let reanchored: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM audit_log WHERE type = 're_anchor'
         AND json_extract(payload, '$.look') = ? AND json_extract(payload, '$.version') = 3
         AND json_extract(payload, '$.gauge_designation') = ?)",
    )
    .bind(LOOK)
    .bind(readded.id.get())
    .fetch_one(worker.pool())
    .await
    .unwrap();
    assert!(reanchored);
}

#[tokio::test]
async fn withdrawal_gc_deletes_blobs_after_retention() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (contribution, _) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let hash: Vec<u8> = sqlx::query_scalar(
        "SELECT samples_hash FROM contribution_images WHERE contribution_id = ?",
    )
    .bind(contribution.as_str())
    .fetch_one(worker.pool())
    .await
    .expect("hash");
    let path = worker.config().blobs.join(hex(&hash));
    assert!(path.exists());
    sqlx::query(
        "INSERT INTO withdrawals (id, contribution_id, credential_id, requested_at, delete_after, status)
         VALUES (?, ?, ?, 0, ?, 'pending')",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(contribution.as_str())
    .bind(credential.as_str())
    .bind(0_i64)
    .execute(worker.pool())
    .await
    .expect("withdrawal");

    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(contribution.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("gc");

    assert!(!path.exists());
    let blobs = count(worker, "SELECT COUNT(*) FROM blobs").await;
    assert_eq!(blobs, 0);
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM withdrawals WHERE contribution_id = ?")
            .bind(contribution.as_str())
            .fetch_one(worker.pool())
            .await
            .expect("withdrawal status");
    assert_eq!(status.as_deref(), Some("deleted"));
}

async fn admit_root(worker: &Worker, seeder: &CredentialId, contribution: &ContributionId) {
    let scope = serde_json::json!({"rules": [{"body": BODY, "look": LOOK}]}).to_string();
    sqlx::query(
        "INSERT INTO root_admissions
         (id, admitted_by, contribution_id, scope, reason, admitted_at)
         VALUES (?, ?, ?, ?, 'test', 0)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(seeder.as_str())
    .bind(contribution.as_str())
    .bind(scope)
    .execute(worker.pool())
    .await
    .expect("root admission");
}

async fn withdraw(worker: &Worker, contribution: &ContributionId, credential: &CredentialId) {
    sqlx::query(
        "INSERT INTO withdrawals
         (id, contribution_id, credential_id, requested_at, delete_after, status)
         VALUES (?, ?, ?, 0, 0, 'pending')",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(contribution.as_str())
    .bind(credential.as_str())
    .execute(worker.pool())
    .await
    .expect("withdrawal");
}

async fn defer(worker: &Worker, contribution: &ContributionId, due_at: i64) {
    sqlx::query(
        "UPDATE contributions SET render_class = 'monochrome', deferred_until = ? WHERE id = ?",
    )
    .bind(due_at)
    .bind(contribution.as_str())
    .execute(worker.pool())
    .await
    .expect("deferred contribution");
    sqlx::query(
        "UPDATE contribution_images SET render_class = 'monochrome' WHERE contribution_id = ?",
    )
    .bind(contribution.as_str())
    .execute(worker.pool())
    .await
    .expect("deferred images");
    sqlx::query(
        "INSERT INTO deferred_expiries (id, contribution_id, due_at, status)
         VALUES (?, ?, ?, 'pending')",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(contribution.as_str())
    .bind(due_at)
    .execute(worker.pool())
    .await
    .expect("expiry");
}

#[cfg(feature = "integration")]
fn read_release(fixture: &Fixture, version: u32) -> looklab_worker::ReleaseRecord {
    let path = fixture
        .site
        .join(format!("data/looks/{LOOK}/{version}.0.0/release.json"));
    serde_json::from_slice(&std::fs::read(path).expect("release record")).expect("release json")
}

#[cfg(feature = "integration")]
#[derive(Debug, PartialEq, Eq)]
struct BodyParameterPin {
    revision: looklab_schema::RealizationRevisionId,
    stage: looklab_server::model_store::RealizationStage,
    body_params: looklab_schema::Sha256Hex,
    control_response: Option<looklab_schema::Sha256Hex>,
}

#[cfg(feature = "integration")]
async fn pinned_body_params(
    worker: &Worker,
    target: looklab_schema::TargetVersion,
) -> Vec<BodyParameterPin> {
    use looklab_schema::{
        ArtifactRole, BodyStateStage, MatchParams, MatchStage, RealizationRevisionId, Sha256Hex,
    };
    use looklab_server::model_store::{self, RealizationStage};

    let mut conn = worker.pool().acquire().await.expect("connection");
    let family_target = looklab_schema::FamilyTargetId {
        family: looklab_schema::LookId::new(LOOK).expect("family"),
        version: target,
    };
    let calibration = model_store::family_calibration_pin(&mut conn, &family_target)
        .await
        .expect("family calibration")
        .expect("fitted target pins a calibration");
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM model_realization_revisions
         WHERE family = ? AND target_version = ? AND status = 'candidate'
         ORDER BY id",
    )
    .bind(LOOK)
    .bind(i64::from(target.get()))
    .fetch_all(&mut *conn)
    .await
    .expect("release realization revisions");
    let mut pins = Vec::with_capacity(ids.len());
    let read_pin = |hash: Sha256Hex| {
        let bytes = std::fs::read(worker.config().blobs.join(hash.to_hex())).expect("pinned blob");
        assert_eq!(Sha256Hex::from_bytes(Sha256::digest(&bytes).into()), hash);
        bytes
    };
    for id in ids {
        let id = RealizationRevisionId::new(id).expect("revision ID");
        let revision = model_store::realization_revision(&mut conn, &id)
            .await
            .expect("realization revision")
            .expect("revision exists");
        assert_eq!(revision.subject.body.as_str(), BODY);
        let state = model_store::body_state(
            &mut conn,
            &revision.subject.body,
            revision.body_state_version,
        )
        .await
        .expect("body state")
        .expect("revision pins a body state");
        assert_eq!(
            model_store::calibration_body_state(&mut conn, calibration, &revision.subject.body)
                .await
                .expect("calibrated body state"),
            Some(revision.body_state_version)
        );
        let body_params = state.pins.body_params.sha256;
        let params: MatchParams =
            serde_json::from_slice(&read_pin(body_params)).expect("pinned body parameters");
        assert_eq!(params.body, revision.subject.body);
        let stage = match state.stage {
            BodyStateStage::Native => MatchStage::Native,
            BodyStateStage::Published => MatchStage::Published,
        };
        assert_eq!(params.stage, stage);
        let control_response = revision
            .artifacts
            .iter()
            .find(|artifact| artifact.role == ArtifactRole::ControlResponse)
            .map(|artifact| {
                read_pin(artifact.sha256);
                artifact.sha256
            });
        let native: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM model_subject_revisions
             WHERE subject_key = ? AND revision = ? AND role = ?)",
        )
        .bind(realization_subject().as_str())
        .bind(i64::from(revision.version.get()))
        .bind(model_store::SubjectRevisionRole::Native.as_str())
        .fetch_one(&mut *conn)
        .await
        .expect("native revision role");
        pins.push(BodyParameterPin {
            revision: id,
            stage: if native {
                RealizationStage::Native
            } else {
                RealizationStage::Recipe
            },
            body_params,
            control_response,
        });
    }
    assert!(
        pins.iter().any(|pin| pin.stage == RealizationStage::Native),
        "target does not pin a native realization"
    );
    pins
}

async fn refit(worker: &Worker) {
    worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: vec![looklab_upload::BodyId::new(BODY).expect("body")],
            },
            0,
        )
        .await
        .expect("enqueue");
    let drained = worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await;
    if std::env::var_os("LOOKLAB_DUMP_STATE").is_some() {
        dump_state(worker, "refit").await;
    }
    drained.expect("refit");
}

async fn refit_once(worker: &Worker, bodies: &[BodyId]) {
    let job = worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: bodies.to_vec(),
            },
            0,
        )
        .await
        .expect("enqueue");
    assert_eq!(worker.run_once().await.expect("refit"), Some(job));
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("scoped refit jobs");
}

#[cfg(feature = "integration")]
async fn assert_no_successor_refit(worker: &Worker) {
    const NIGHTLY_JOBS: &str = "SELECT COUNT(*) FROM jobs WHERE kind = 'nightly_refit'";
    let refits = count(worker, NIGHTLY_JOBS).await;
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("drain assessments and publication");
    assert_eq!(count(worker, NIGHTLY_JOBS).await, refits);
}

#[tokio::test]
async fn a_missing_body_transform_is_reported_without_failing_the_job() {
    let fixture = fixture_with(false, add_body_without_pinned_transform).await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "seeder", 1.2).await;
    add_contribution_for_body(
        worker,
        &credential,
        &dataset,
        &[0, 1],
        100,
        NO_PINNED_TRANSFORM,
        "provia",
    )
    .await;
    refit_once(worker, &[BodyId::new(NO_PINNED_TRANSFORM).expect("body")]).await;
    let reason: String = sqlx::query_scalar(
        "SELECT waiting_reason FROM model_calibration_schedule WHERE active = 1",
    )
    .fetch_one(worker.pool())
    .await
    .unwrap();
    assert_eq!(reason, "input_transform");
    assert_eq!(count(worker, "SELECT COUNT(*) FROM look_versions").await, 0);
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_first_family_publication_selects_its_realization_for_experimental_matching() {
    use looklab_schema::{
        ArtifactRole, BodyId as SchemaBodyId, BodyRealizationId, ControlEpochId, ModelSubject,
        ModelVersionId, ProjectionUse, RealizationRevisionId, SimKey,
    };
    use looklab_server::model_store;

    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    set_capture_month(worker, &images[0], 3).await;
    refit_once(worker, &[BodyId::new(BODY).expect("body")]).await;
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM model_family_heads
             WHERE family = 'classic-chrome' AND head_version = 1",
        )
        .await,
        1,
        "the refit is the family's first publication"
    );

    let realization = BodyRealizationId {
        body: SchemaBodyId::new(BODY).expect("body"),
        epoch: ControlEpochId::new(1),
        native_sim: SimKey::new(SIM).expect("sim"),
    };
    let subject = ModelSubject::BodyRealization { realization }.key();
    let mut conn = worker.pool().acquire().await.expect("connection");
    let candidates: Vec<RealizationRevisionId> =
        model_store::realization_revisions(&mut conn, Some(&subject))
            .await
            .expect("revisions")
            .into_iter()
            .filter(|revision| {
                revision.target.version.get() == 1
                    && revision
                        .artifacts
                        .iter()
                        .any(|artifact| artifact.role == ArtifactRole::RealizationParams)
            })
            .map(|revision| revision.id)
            .collect();
    assert!(
        !candidates.is_empty(),
        "the first publication persists a realization candidate"
    );
    let projections =
        model_store::current_projections(&mut conn, &subject, ProjectionUse::ExperimentalMatch)
            .await
            .expect("projections");
    let selected: Vec<RealizationRevisionId> = projections
        .iter()
        .filter_map(|projection| match &projection.selected_candidate {
            Some(ModelVersionId::BodyRealization { realization }) => {
                Some(RealizationRevisionId::for_version(realization))
            }
            _ => None,
        })
        .collect();
    assert!(
        !selected.is_empty()
            && selected
                .iter()
                .all(|revision| candidates.contains(revision)),
        "experimental matching selects a first-publication candidate: {projections:?}"
    );
    let seed_limitation: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM model_reports WHERE subject_key = ?
         AND limitations LIKE '%Calibration lane: seed.%')",
    )
    .bind(subject.as_str())
    .fetch_one(&mut *conn)
    .await
    .unwrap();
    assert!(
        seed_limitation,
        "the assessed realization records its seed calibration limitation"
    );
    let reports = model_store::reports(&mut conn).await.unwrap();
    assert!(reports.iter().any(|stored| {
        stored.report.subject.key() == subject
            && stored
                .report
                .limitations
                .contains(&looklab_schema::Limitation::CalibrationNotSeparable)
    }));
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_dual_illuminant_transform_file_resolves_per_image() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let transform = "format: looklab-transform/1
version: 2
color_matrices:
  - cct: 2856.0
    xyz_to_camera:
      - [1.0, 0.0, 0.0]
      - [0.0, 1.0, 0.0]
      - [0.0, 0.0, 1.0]
  - cct: 6504.0
    xyz_to_camera:
      - [1.0, 0.0, 0.0]
      - [0.0, 1.0, 0.0]
      - [0.0, 0.0, 1.0]
";
    std::fs::write(
        worker.config().transforms.join("fujifilm-x-t5.yaml"),
        transform,
    )
    .expect("transform");
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    add_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    refit(worker).await;
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        1
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn root_admissions_feed_the_root_gate_and_the_manifest_dependencies() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (contribution, _) = add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[0, 1, 2, 3, 4, 5],
        100,
        ContributionKind::Chart,
        ContributionIntent::Native,
        None,
        "[]",
    )
    .await;
    admit_root(worker, &credential, &contribution).await;
    refit(worker).await;

    let release = read_release(&fixture, 1);
    let gate = release.gate.as_ref().expect("first release gate");
    assert_eq!(release.provenance.root_admissions.len(), 1);
    assert!(
        gate.root_previous.probes > 0,
        "no root probe measurements: {:?}",
        gate.root_previous
    );
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM version_depends_on_root").await,
        1
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_root_revoked_before_the_manifest_write_holds_the_candidate() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (contribution, images) = add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[0, 1, 2, 3, 4, 5],
        100,
        ContributionKind::Chart,
        ContributionIntent::Native,
        None,
        "[]",
    )
    .await;
    set_capture_months(worker, &images, 3).await;
    admit_root(worker, &credential, &contribution).await;
    let root: String = sqlx::query_scalar("SELECT id FROM root_admissions")
        .fetch_one(worker.pool())
        .await
        .expect("root admission");
    let trigger = format!(
        "CREATE TRIGGER revoke_before_manifest AFTER INSERT ON look_versions
         WHEN NEW.look = '{LOOK}' AND NEW.status = 'provisional'
         BEGIN UPDATE root_admissions SET revoked_at = 1 WHERE id = '{root}'; END"
    );
    sqlx::query(&trigger)
        .execute(worker.pool())
        .await
        .expect("trigger");

    worker
        .enqueue(&JobPayload::NightlyRefit { bodies: Vec::new() }, 0)
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("jobs");

    let revoked_at: Option<i64> =
        sqlx::query_scalar("SELECT revoked_at FROM root_admissions WHERE id = ?")
            .bind(&root)
            .fetch_one(worker.pool())
            .await
            .expect("root admission");
    assert!(revoked_at.is_some(), "root revocation did not occur");

    assert!(
        looklab_worker::db::manifest_artifacts(worker.pool(), LOOK, 1)
            .await
            .expect("manifest")
            .is_none(),
        "a revoked root must not back a new release"
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions
             WHERE look = 'classic-chrome' AND status IN ('published', 'rooted')"
        )
        .await,
        0
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn recipe_data_does_not_change_the_look_and_the_recipe_stage_is_persisted() {
    let plain = fixture().await;
    let recipe = fixture().await;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let ids: Vec<_> = (1..=9)
        .map(|index| uuid::Uuid::from_u128((4598 << 64) + index).to_string())
        .collect();
    for fixture in [&plain, &recipe] {
        let credential = holdout_fixture_credential(&fixture.worker).await;
        let (_, native) = add_reference_contribution(
            &fixture.worker,
            &credential,
            &dataset,
            &[0, 1, 2, 3, 4, 5],
            100,
        )
        .await;
        set_capture_months(&fixture.worker, &native, 3).await;
        assign_image_ids(&fixture.worker, &native, &ids[..6]).await;
    }
    let recipe_credential = insert_credential(
        &recipe.worker,
        CredentialId::try_from("00000000-0000-4000-8000-000000000003".to_owned()).unwrap(),
        "new",
        0.5,
    )
    .await;
    let (_, recipes) = add_contribution_with(
        &recipe.worker,
        &recipe_credential,
        &dataset,
        &[0, 1, 2],
        200,
        ContributionKind::Rerender,
        ContributionIntent::Recipe,
        Some(LOOK),
        RECIPE_EVIDENCE_SETTINGS,
    )
    .await;
    set_capture_months(&recipe.worker, &recipes, 3).await;
    assign_image_ids(&recipe.worker, &recipes, &ids[6..]).await;
    refit(&plain.worker).await;
    refit(&recipe.worker).await;

    let plain_look = std::fs::read(
        plain
            .site
            .join(format!("data/looks/{LOOK}/1.0.0/look.looklab")),
    )
    .expect("plain look");
    let recipe_look = std::fs::read(
        recipe
            .site
            .join(format!("data/looks/{LOOK}/1.0.0/look.looklab")),
    )
    .expect("recipe look");
    let plain_look = looklab_model::LookDocument::decode(&plain_look)
        .expect("plain document")
        .layers
        .expect("plain layers");
    let recipe_look = looklab_model::LookDocument::decode(&recipe_look)
        .expect("recipe document")
        .layers
        .expect("recipe layers");
    let probes = looklab_model::probes::v1();
    for probe in &probes.probes {
        let without = plain_look.eval(probe.xyz).to_array();
        let with = recipe_look.eval(probe.xyz).to_array();
        for channel in 0..3 {
            assert!(
                (without[channel] - with[channel]).abs() < 1.0e-6,
                "recipe data entered theta_L at {:?}: {without:?} vs {with:?}",
                probe.id
            );
        }
    }

    let pins = pinned_body_params(
        &recipe.worker,
        looklab_schema::TargetVersion::new(1).unwrap(),
    )
    .await;
    assert!(
        pins.iter().any(|pin| {
            pin.stage == looklab_server::model_store::RealizationStage::Recipe
                && pin.control_response.is_some()
        }),
        "recipe stage control response missing"
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_legacy_component_joint_head_reanchors_on_its_native_body_state() {
    use looklab_schema::{
        BodyStateStage, ExposureModeKey, MatchParams, MatchStage, Sha256Hex, WbModeKey,
    };
    use looklab_server::admin;
    use looklab_server::model_store::{self, RealizationStage};

    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let ids: Vec<_> = (1..=9)
        .map(|index| uuid::Uuid::from_u128((4598 << 64) + index).to_string())
        .collect();
    let credential = holdout_fixture_credential(worker).await;
    let (_, native) =
        add_reference_contribution(worker, &credential, &dataset, &[0, 1, 2, 3, 4, 5], 100).await;
    set_capture_months(worker, &native, 3).await;
    assign_image_ids(worker, &native, &ids[..6]).await;
    let recipe_credential = insert_credential(
        worker,
        CredentialId::try_from("00000000-0000-4000-8000-000000000003".to_owned()).unwrap(),
        "new",
        0.5,
    )
    .await;
    let (_, recipes) = add_contribution_with(
        worker,
        &recipe_credential,
        &dataset,
        &[0, 1, 2],
        200,
        ContributionKind::Rerender,
        ContributionIntent::Recipe,
        Some(LOOK),
        RECIPE_EVIDENCE_SETTINGS,
    )
    .await;
    set_capture_months(worker, &recipes, 3).await;
    assign_image_ids(worker, &recipes, &ids[6..]).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    assert!(read_release(&fixture, 1).gauge_designation.is_none());

    let reference = admin::GaugeReference {
        body: BodyId::new(BODY).unwrap(),
        exposure_mode: ExposureModeKey::new("dr100").unwrap(),
        wb_mode: WbModeKey::new("Daylight").unwrap(),
    };
    let target = looklab_schema::FamilyTargetId {
        family: looklab_schema::LookId::new(LOOK).unwrap(),
        version: looklab_schema::TargetVersion::new(1).unwrap(),
    };
    let pins = pinned_body_params(worker, target.version).await;
    let native = pins
        .iter()
        .find(|pin| pin.stage == RealizationStage::Native)
        .unwrap();
    let recipe = pins
        .iter()
        .find(|pin| pin.stage == RealizationStage::Recipe)
        .unwrap();
    let now = looklab_worker::clock::now_unix();
    let mut tx = model_store::begin_immediate(worker.pool()).await.unwrap();
    let revision = model_store::realization_revision(&mut tx, &native.revision)
        .await
        .unwrap()
        .unwrap();
    let mut state = model_store::body_state(&mut tx, &reference.body, revision.body_state_version)
        .await
        .unwrap()
        .unwrap();
    let mut params: MatchParams = serde_json::from_slice(
        &std::fs::read(
            worker
                .config()
                .blobs
                .join(state.pins.body_params.sha256.to_hex()),
        )
        .unwrap(),
    )
    .unwrap();
    let native_offset = params
        .exposure
        .iter()
        .find(|offset| offset.mode == reference.exposure_mode)
        .unwrap()
        .offset;
    let snapshot = model_store::observe_dependency_snapshot(&mut tx, &state.dependencies, now)
        .await
        .unwrap();
    let mut versions = [state.version; 2];
    for (version, (stage, match_stage, offset)) in versions.iter_mut().zip([
        (BodyStateStage::Native, MatchStage::Native, native_offset),
        (
            BodyStateStage::Published,
            MatchStage::Published,
            native_offset + 0.5,
        ),
    ]) {
        params.stage = match_stage;
        params
            .exposure
            .iter_mut()
            .find(|entry| entry.mode == reference.exposure_mode)
            .unwrap()
            .offset = offset;
        let bytes = serde_json::to_vec(&params).unwrap();
        let hash = Sha256Hex::from_bytes(Sha256::digest(&bytes).into());
        std::fs::write(worker.config().blobs.join(hash.to_hex()), bytes).unwrap();
        state.stage = stage;
        state.version = model_store::reserve_body_state(&mut tx, &reference.body, stage, now)
            .await
            .unwrap();
        state.pins.body_params.sha256 = hash;
        model_store::insert_body_state(&mut tx, &state, &snapshot, now)
            .await
            .unwrap();
        *version = state.version;
    }
    let [native_state, published_state] = versions;

    // Restore the historical representation of this head, including its distinct body stages.
    let triggers: Vec<(String, String)> = sqlx::query_as(
        "SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' AND name IN (
            'model_realization_revisions_no_update', 'model_family_calibration_pins_no_delete',
            'model_calibration_versions_no_delete', 'model_calibration_body_states_no_delete',
            'model_calibration_members_no_delete', 'model_dependencies_no_delete')",
    )
    .fetch_all(&mut *tx)
    .await
    .unwrap();
    assert_eq!(triggers.len(), 6);
    for (name, _) in &triggers {
        sqlx::raw_sql(&format!("DROP TRIGGER {name}"))
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    sqlx::raw_sql(
        "DELETE FROM model_family_native_endpoints;
         DELETE FROM model_family_calibration_pins;
         DELETE FROM model_calibration_current;
         DELETE FROM model_calibration_schedule;
         DELETE FROM model_calibration_pending;
         DELETE FROM model_calibration_members;
         DELETE FROM model_calibration_body_states;
         DELETE FROM model_calibration_versions;
         DELETE FROM model_fit_dispatched;
         DELETE FROM model_dependencies WHERE owner_kind = 'calibration_version' OR kind = 'calibration_version';
         DELETE FROM model_dependency_generations WHERE kind = 'calibration_version';",
    )
    .execute(&mut *tx)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE model_realization_revisions SET estimator = 'component_joint',
             body_state_version = CASE WHEN id = ? THEN ? WHEN id = ? THEN ? ELSE body_state_version END
         WHERE family = ? AND target_version = 1 AND status = 'candidate'",
    )
    .bind(native.revision.as_str())
    .bind(i64::from(native_state.get()))
    .bind(recipe.revision.as_str())
    .bind(i64::from(published_state.get()))
    .bind(LOOK)
    .execute(&mut *tx)
    .await
    .unwrap();
    for (_, sql) in &triggers {
        sqlx::raw_sql(sql).execute(&mut *tx).await.unwrap();
    }
    tx.commit().await.unwrap();
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM model_calibration_versions").await,
        0
    );
    let stages: Vec<String> = sqlx::query_scalar(
        "SELECT state.stage FROM model_realization_revisions revision
         JOIN model_body_states state ON state.body = revision.body AND state.version = revision.body_state_version
         WHERE revision.family = ? AND revision.target_version = 1 AND revision.estimator = 'component_joint'
         ORDER BY revision.version",
    )
    .bind(LOOK)
    .fetch_all(worker.pool())
    .await
    .unwrap();
    assert_eq!(stages, ["native", "published"]);

    let bodies = looklab_server::body_schema::Bodies::load(
        &worker.config().data.join("bodies"),
        &worker.config().snapshot_dir,
    )
    .unwrap();
    let designation = admin::designate_gauge(
        worker.pool(),
        &bodies,
        looklab_trust::Actor::Cli,
        &reference,
        None,
        None,
        "Roll out the designated calibration reference",
    )
    .await
    .unwrap();
    refit(worker).await;

    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    let release = read_release(&fixture, 2);
    let used = release.gauge_designation.expect("designated release");
    assert_eq!(used.designation, designation.id);
    let reanchor = used.reanchor.expect("legacy target re-anchored");
    assert_eq!(reanchor.previous_version, 1);
    assert_eq!(reanchor.previous_reference, Some(reference));
    assert_eq!(reanchor.delta_xi.to_bits(), native_offset.to_bits());
    assert_eq!(release.anchor, 2);
    let mut conn = worker.pool().acquire().await.unwrap();
    assert!(
        model_store::family_calibration_pin(&mut conn, &target)
            .await
            .unwrap()
            .is_none()
    );
    let updated = looklab_schema::FamilyTargetId {
        version: looklab_schema::TargetVersion::new(2).unwrap(),
        ..target
    };
    assert!(
        model_store::family_calibration_pin(&mut conn, &updated)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn bounties_score_pending_recipes_and_prune_withdrawn_ones() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    add_controlled_evidence(worker, &credential, &dataset, RECIPE_EVIDENCE_SETTINGS).await;
    refit(worker).await;

    let recipe_credential = add_credential(worker, "endorsed", 1.0).await;
    let (recipe, _) = add_contribution_with(
        worker,
        &recipe_credential,
        &dataset,
        &[0, 1, 2],
        200,
        ContributionKind::Rerender,
        ContributionIntent::Recipe,
        Some(LOOK),
        RECIPE_SETTINGS,
    )
    .await;
    refit(worker).await;
    worker
        .enqueue(&JobPayload::Bounties, 0)
        .await
        .expect("enqueue bounties");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("bounties");

    let (
        measured,
        predicted,
        n_verifications,
        look_version,
        input_transform,
        control_response,
        source_realization,
        source_body_state,
    ): (f64, f64, i64, i64, i64, i64, String, i64) = sqlx::query_as(
        "SELECT measured_de, predicted_de, n_verifications, look_version,
                input_transform_version, control_response_version,
                source_realization, source_body_state
         FROM recipe_scores WHERE target_look = ? AND body_id = ?",
    )
    .bind(LOOK)
    .bind(BODY)
    .fetch_one(worker.pool())
    .await
    .expect("recipe score");
    assert_eq!(n_verifications, 1);
    let status: String = sqlx::query_scalar(
        "SELECT status FROM recipe_scores WHERE target_look = ? AND body_id = ?",
    )
    .bind(LOOK)
    .bind(BODY)
    .fetch_one(worker.pool())
    .await
    .expect("recipe score status");
    assert_eq!(status, "assessed");
    assert!(measured.is_finite() && measured >= 0.0, "{measured}");
    assert!(
        predicted.is_finite() && predicted >= 0.0,
        "the realized prediction must be measured, not a baseline: {predicted}"
    );
    assert!(
        count(worker, "SELECT COUNT(*) FROM recipe_observations").await > 0,
        "no recipe observations"
    );
    let head: i64 =
        sqlx::query_scalar("SELECT head_version FROM model_family_heads WHERE family = ?")
            .bind(LOOK)
            .fetch_one(worker.pool())
            .await
            .expect("family head");
    assert_eq!(
        look_version, head,
        "recipe scores must pin the selected family target"
    );
    assert!(
        input_transform > 0 && control_response > 0,
        "recipe scores must carry the source realization versions"
    );
    assert!(
        !source_realization.is_empty() && source_body_state > 0,
        "recipe scores must pin the exact source realization and body state"
    );
    let bound: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_realization_revisions
         WHERE id = ? AND body_state_version = ?",
    )
    .bind(&source_realization)
    .bind(source_body_state)
    .fetch_one(worker.pool())
    .await
    .expect("source binding");
    assert_eq!(bound, 1, "the source binding must name the stored revision");
    let observations: Vec<(i64, i64, i64, String, i64)> = sqlx::query_as(
        "SELECT DISTINCT look_version, input_transform_version, control_response_version,
                source_realization, source_body_state
         FROM recipe_observations WHERE target_look = ? AND body_id = ?",
    )
    .bind(LOOK)
    .bind(BODY)
    .fetch_all(worker.pool())
    .await
    .expect("recipe observations");
    assert_eq!(
        observations,
        vec![(
            head,
            input_transform,
            control_response,
            source_realization,
            source_body_state
        )],
        "observations must pin the selected target and source realization"
    );
    let reachability: Option<i64> = sqlx::query_scalar(
        "SELECT reachable FROM recipe_residuals WHERE target_look = ? AND body_id = ? LIMIT 1",
    )
    .bind(LOOK)
    .bind(BODY)
    .fetch_one(worker.pool())
    .await
    .expect("recipe residual reachability");
    assert_eq!(
        reachability, None,
        "unassessed reachability must not become a claim"
    );
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM bounties").await,
        0,
        "unassessed regions do not become bounties"
    );

    sqlx::query("UPDATE contributions SET status = 'withdrawn' WHERE id = ?")
        .bind(recipe.as_str())
        .execute(worker.pool())
        .await
        .expect("withdraw recipe");
    worker
        .enqueue(&JobPayload::Bounties, 0)
        .await
        .expect("enqueue bounties");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("bounties");

    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM recipe_observations").await,
        0
    );
    assert_eq!(count(worker, "SELECT COUNT(*) FROM recipe_scores").await, 0);
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_published_but_unselected_version_is_not_a_recipe_target() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    add_reference_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[4, 5],
        101,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        RECIPE_EVIDENCE_SETTINGS,
    )
    .await;
    refit(worker).await;

    let recipe_credential = add_credential(worker, "endorsed", 1.0).await;
    let _ = add_contribution_with(
        worker,
        &recipe_credential,
        &dataset,
        &[0, 1, 2],
        200,
        ContributionKind::Rerender,
        ContributionIntent::Recipe,
        Some(LOOK),
        RECIPE_SETTINGS,
    )
    .await;
    refit(worker).await;

    sqlx::query(
        "INSERT INTO look_versions (id, look, version, status, changelog, created_at)
         VALUES ('unselected-v2', ?, 2, 'published', '', 0)",
    )
    .bind(LOOK)
    .execute(worker.pool())
    .await
    .expect("unselected version");
    sqlx::query(
        "INSERT INTO version_manifests (look_version_id, artifacts, created_at)
         SELECT 'unselected-v2', m.artifacts, 0 FROM version_manifests m
         JOIN look_versions v ON v.id = m.look_version_id
         WHERE v.look = ? AND v.version = 1",
    )
    .bind(LOOK)
    .execute(worker.pool())
    .await
    .expect("unselected manifest");

    worker
        .enqueue(&JobPayload::Bounties, 0)
        .await
        .expect("enqueue bounties");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("bounties");

    let head: i64 =
        sqlx::query_scalar("SELECT head_version FROM model_family_heads WHERE family = ?")
            .bind(LOOK)
            .fetch_one(worker.pool())
            .await
            .expect("family head");
    assert_eq!(head, 1, "the family head must stay at the selected version");
    let versions: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT look_version FROM recipe_observations
         WHERE target_look = ? AND body_id = ?",
    )
    .bind(LOOK)
    .bind(BODY)
    .fetch_all(worker.pool())
    .await
    .expect("recipe observation versions");
    assert_eq!(versions, vec![1], "an unselected version is not analyzed");
    let score_versions: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT look_version FROM recipe_scores WHERE target_look = ? AND body_id = ?",
    )
    .bind(LOOK)
    .bind(BODY)
    .fetch_all(worker.pool())
    .await
    .expect("recipe score versions");
    assert_eq!(
        score_versions,
        vec![1],
        "an unselected version is not scored"
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn recipes_without_a_fitted_control_response_are_committed_unassessed() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    add_contribution(worker, &credential, &dataset, &[0, 1, 2, 3, 4, 5], 100).await;
    refit(worker).await;

    let recipe_credential = add_credential(worker, "endorsed", 1.0).await;
    add_contribution_with(
        worker,
        &recipe_credential,
        &dataset,
        &[0, 1, 2],
        200,
        ContributionKind::Rerender,
        ContributionIntent::Recipe,
        Some(LOOK),
        "[]",
    )
    .await;
    worker
        .enqueue(&JobPayload::Bounties, 0)
        .await
        .expect("enqueue bounties");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("bounties");

    type ScoreRow = (String, Option<String>, Option<f64>, Option<f64>, i64, i64);
    let scores: Vec<ScoreRow> = sqlx::query_as(
        "SELECT status, status_reason, predicted_de, measured_de, n_verifications,
                    look_version
             FROM recipe_scores WHERE target_look = ? AND body_id = ?",
    )
    .bind(LOOK)
    .bind(BODY)
    .fetch_all(worker.pool())
    .await
    .expect("recipe scores");
    let head = family_head_version(worker, LOOK)
        .await
        .expect("family head");
    assert_eq!(
        scores,
        vec![(
            "unassessed".to_owned(),
            Some("no_fitted_control_response".to_owned()),
            None,
            None,
            0,
            head
        )]
    );
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM recipe_observations").await,
        0
    );
}

/// Non-diagnostic realization revisions that publish a control response, with the
/// provenance their fit resume records.
#[cfg(feature = "integration")]
async fn published_control_responses(worker: &Worker) -> Vec<serde_json::Value> {
    let resumes: Vec<String> = sqlx::query_scalar(
        "SELECT lower(resume.artifact_sha256)
         FROM model_artifact_bindings crm
         JOIN model_artifact_bindings resume
           ON resume.owner_kind = crm.owner_kind AND resume.owner_id = crm.owner_id
          AND resume.role = 'fit_resume'
         WHERE crm.owner_kind = 'realization_revision' AND crm.role = 'control_response'
           AND NOT EXISTS (
               SELECT 1 FROM model_artifact_bindings diagnostic
               WHERE diagnostic.owner_kind = crm.owner_kind
                 AND diagnostic.owner_id = crm.owner_id AND diagnostic.role = 'fit_diagnostic'
           )",
    )
    .fetch_all(worker.pool())
    .await
    .expect("control response bindings");
    resumes
        .iter()
        .map(|sha| {
            let bytes = std::fs::read(worker.config().blobs.join(sha)).expect("fit resume");
            let resume: serde_json::Value = serde_json::from_slice(&bytes).expect("resume json");
            resume["control_response"].clone()
        })
        .collect()
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn the_control_response_stage_runs_only_on_non_default_evidence() {
    let defaults = fixture().await;
    let controlled = fixture().await;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(&defaults.worker).await;
    add_reference_contribution(
        &defaults.worker,
        &credential,
        &dataset,
        &[0, 1, 2, 3, 4, 5],
        100,
    )
    .await;
    let credential = holdout_fixture_credential(&controlled.worker).await;
    add_controlled_evidence(
        &controlled.worker,
        &credential,
        &dataset,
        NONDEFAULT_SETTINGS,
    )
    .await;
    refit(&defaults.worker).await;
    refit(&controlled.worker).await;

    assert_eq!(
        published_control_responses(&defaults.worker).await,
        Vec::<serde_json::Value>::new(),
        "default-only evidence publishes no control response"
    );
    let native_prediction: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_realization_revisions revision
         WHERE revision.status = 'candidate'
           AND EXISTS (SELECT 1 FROM model_artifact_bindings binding
                       WHERE binding.owner_kind = 'realization_revision'
                         AND binding.owner_id = revision.id
                         AND binding.role = 'native_warm_state')
           AND EXISTS (SELECT 1 FROM model_artifact_bindings binding
                       WHERE binding.owner_kind = 'realization_revision'
                         AND binding.owner_id = revision.id
                         AND binding.role = 'realization_params')",
    )
    .fetch_one(defaults.worker.pool())
    .await
    .expect("native candidates");
    assert!(
        native_prediction > 0,
        "a default-only native revision keeps its realization parameters for native prediction"
    );
    let fitted = published_control_responses(&controlled.worker).await;
    assert!(
        !fitted.is_empty(),
        "non-default evidence fits a control response"
    );
    for provenance in &fitted {
        assert_eq!(provenance["fitted_from_evidence"], true);
        assert_eq!(
            provenance["evidence"]["native"]
                .as_array()
                .expect("native evidence")
                .len(),
            2
        );
    }
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn card_renders_never_change_a_fit_and_verify_per_firmware() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, native) = add_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    set_capture_months(worker, &native, 3).await;
    refit(worker).await;

    let look_path = fixture
        .site
        .join(format!("data/looks/{LOOK}/1.0.0/look.looklab"));
    let before = std::fs::read(&look_path).expect("published look");
    let target = looklab_schema::TargetVersion::new(1).unwrap();
    let params_before = pinned_body_params(worker, target).await;
    let card_path = fixture
        .site
        .join(format!("data/looks/{LOOK}/1.0.0/{}", CARD_ARTIFACT));
    let published = read_card(&std::fs::read(&card_path).expect("card artifact")).expect("card");
    let tag = looklab_meta::parse_render_tag(&format!(
        "looklab-card/1 fw=acme-sim/2.0.1 look={LOOK}@1.0.0 cid={}",
        hex(&published.cid_prefix())
    ))
    .expect("render tag");

    let card_credential = add_credential(worker, "endorsed", 1.0).await;
    let (card, card_images) = add_card_contribution(
        worker,
        &card_credential,
        &dataset,
        &[0, 1],
        200,
        &CardDeclaration::Tagged(tag),
    )
    .await;
    // Intake queues the consistency job; for a card batch it validates and queues verification.
    worker
        .enqueue(
            &JobPayload::ConsistencyScore {
                contribution_id: card.clone(),
            },
            0,
        )
        .await
        .expect("enqueue intake");
    refit(worker).await;

    assert_eq!(
        image_field(worker, &card_images[0], "status")
            .await
            .as_deref()
            .and_then(ImageOutcome::parse),
        Some(ImageOutcome::Accepted)
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        1
    );
    assert_eq!(std::fs::read(&look_path).expect("look"), before);
    assert_eq!(pinned_body_params(worker, target).await, params_before);

    let (firmware, images, median, p95): (String, i64, f64, f64) = sqlx::query_as(
        "SELECT firmware_id, images, median_de, p95_de FROM card_verifications
     WHERE look_slug = ? AND look_version = '1.0.0'",
    )
    .bind(LOOK)
    .fetch_one(worker.pool())
    .await
    .expect("card verification row");
    assert_eq!(firmware, "acme-sim");
    assert_eq!(images, 2);
    assert!(median.is_finite() && median >= 0.0, "{median}");
    assert!(p95 >= median && p95.is_finite(), "{p95} < {median}");

    // A tag naming another card is rejected before it can add images to a score.
    let mismatched = looklab_meta::parse_render_tag(&format!(
        "looklab-card/1 fw=acme-sim/2.0.1 look={LOOK}@1.0.0 cid={}",
        hex(&[0_u8; 8])
    ))
    .expect("render tag");
    let (rejected, rejected_images) = add_card_contribution(
        worker,
        &card_credential,
        &dataset,
        &[2],
        300,
        &CardDeclaration::Tagged(mismatched),
    )
    .await;
    worker
        .enqueue(
            &JobPayload::ConsistencyScore {
                contribution_id: rejected.clone(),
            },
            0,
        )
        .await
        .expect("enqueue intake");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("card validation");
    let status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
        .bind(rejected.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("contribution status");
    assert_eq!(
        ContributionStatus::parse(&status).expect("known status"),
        ContributionStatus::Quarantined
    );
    assert!(
        image_field(worker, &rejected_images[0], "status_reason")
            .await
            .is_some()
    );
    let images: i64 = sqlx::query_scalar(
        "SELECT COALESCE(SUM(images), 0) FROM card_verifications WHERE look_slug = ?",
    )
    .bind(LOOK)
    .fetch_one(worker.pool())
    .await
    .expect("verification images");
    assert_eq!(images, 2);
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_release_carries_a_verifiable_preview_lut() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    for image in images {
        set_capture_month(worker, &image, 3).await;
    }
    refit(worker).await;

    let directory = fixture.site.join(format!("data/looks/{LOOK}/1.0.0"));
    let manifest: VersionManifest =
        serde_json::from_slice(&std::fs::read(directory.join("manifest.json")).expect("manifest"))
            .expect("manifest json");
    let bytes = std::fs::read(directory.join("preview.lut33")).expect("preview lut");
    assert_eq!(bytes.len(), looklab_publish::LUT_BYTES);
    verify_artifact(
        &manifest,
        &looklab_publish::ArtifactName::new("preview.lut33").expect("name"),
        &bytes,
    )
    .expect("preview artifact hash");

    let card = std::fs::read(directory.join(looklab_publish::CARD_ARTIFACT)).expect("card");
    verify_artifact(
        &manifest,
        &looklab_publish::ArtifactName::new(looklab_publish::CARD_ARTIFACT).expect("name"),
        &card,
    )
    .expect("card artifact hash");
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn the_site_publishes_scenes_and_every_audit_kind() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    add_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    let payload = serde_json::json!({
        "event": "grant_created",
        "actor": credential.as_str(),
        "subject": credential.as_str(),
        "grant": "seeder",
        "reason": "test grant",
    });
    sqlx::query("INSERT INTO audit_log (type, payload, ts) VALUES ('grant_created', ?, 0)")
        .bind(payload.to_string())
        .execute(worker.pool())
        .await
        .expect("audit row");
    refit(worker).await;

    let scenes: looklab_publish::SceneIndex = serde_json::from_slice(
        &std::fs::read(fixture.site.join("data/scenes/index.json")).expect("scene index"),
    )
    .expect("scene index json");
    assert_eq!(scenes.scenes.len(), 3);
    for scene in &scenes.scenes {
        assert!(
            fixture.site.join(scene.path.as_str()).exists(),
            "missing {}",
            scene.path.as_str()
        );
    }

    let log: looklab_publish::AuditLog = serde_json::from_slice(
        &std::fs::read(fixture.site.join("data/audit-log.json")).expect("audit log"),
    )
    .expect("audit log json");
    assert!(
        log.entries
            .iter()
            .any(|entry| matches!(entry.event, looklab_publish::AuditEvent::Grant { .. })),
        "grant not published"
    );
    assert!(
        log.entries
            .iter()
            .any(|entry| matches!(entry.event, looklab_publish::AuditEvent::Release { .. })),
        "release not published"
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn publish_rejects_bytes_that_do_not_match_the_manifest() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    add_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    refit(worker).await;

    let directory = fixture.site.join(format!("data/looks/{LOOK}/1.0.0"));
    let manifest: VersionManifest =
        serde_json::from_slice(&std::fs::read(directory.join("manifest.json")).expect("manifest"))
            .expect("manifest json");
    let artifact = manifest
        .artifacts
        .iter()
        .find(|artifact| artifact.name.as_str() == "look.looklab")
        .expect("look artifact");
    std::fs::write(
        worker.config().blobs.join(artifact.sha256.as_str()),
        b"corrupt",
    )
    .expect("corrupt blob");
    worker
        .enqueue(&JobPayload::PublishSite, 0)
        .await
        .expect("enqueue publish");
    let error = worker.run_once().await.expect_err("hash mismatch");
    assert!(
        matches!(error, looklab_worker::WorkerError::Data(_)),
        "{error}"
    );
}

#[tokio::test]
async fn a_claim_fences_state_changes_by_attempt() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    worker
        .enqueue(&JobPayload::HonestDuplicateMerge, 0)
        .await
        .expect("enqueue");
    let first =
        looklab_worker::jobs::claim(worker.pool(), 10, 100, looklab_worker::jobs::Lane::All)
            .await
            .expect("claim")
            .expect("job");
    assert_eq!(first.attempts, 1);
    let second =
        looklab_worker::jobs::claim(worker.pool(), 10, 200, looklab_worker::jobs::Lane::All)
            .await
            .expect("reclaim")
            .expect("job");
    assert_eq!(second.id, first.id);
    assert_eq!(second.attempts, 2);
    assert!(
        !looklab_worker::jobs::complete(worker.pool(), &first.id, first.attempts)
            .await
            .expect("complete")
    );
    let status: String = sqlx::query_scalar("SELECT status FROM jobs WHERE id = ?")
        .bind(first.id.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("status");
    assert_eq!(status, "running");
    assert!(
        looklab_worker::jobs::complete(worker.pool(), &second.id, second.attempts)
            .await
            .expect("complete")
    );
}

#[tokio::test]
async fn withdrawal_gc_releases_a_shared_blob_once() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (first, _) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let (second, _) = add_contribution(worker, &credential, &dataset, &[0], 200).await;
    let hash: Vec<u8> = sqlx::query_scalar(
        "SELECT samples_hash FROM contribution_images WHERE contribution_id = ?",
    )
    .bind(first.as_str())
    .fetch_one(worker.pool())
    .await
    .expect("hash");
    let path = worker.config().blobs.join(hex(&hash));
    assert_eq!(
        count(worker, "SELECT ref_count FROM blobs LIMIT 1",).await,
        2
    );
    withdraw(worker, &first, &credential).await;
    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(first.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("gc");
    assert!(path.exists());
    assert_eq!(
        count(worker, "SELECT ref_count FROM blobs LIMIT 1").await,
        1
    );

    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(first.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("retry gc");
    assert!(path.exists());
    assert_eq!(
        count(worker, "SELECT ref_count FROM blobs LIMIT 1").await,
        1
    );

    withdraw(worker, &second, &credential).await;
    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(second.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("gc");
    assert!(!path.exists());
    assert_eq!(count(worker, "SELECT COUNT(*) FROM blobs").await, 0);
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_consistency_retry_preserves_a_quarantine() {
    use looklab_server::model_store::DiagnosticVerdict;

    let fixture = fixture().await;
    let worker = &fixture.worker;
    let config = SynthConfig {
        seed: 21,
        images: 8,
        samples_per_image: 128,
        ..SynthConfig::default()
    };
    let truth = looklab_fit::synth::truth_look(config.seed);
    let other = mislabelled_look(&truth);
    let dataset = looklab_fit::synth::dataset_with(
        &config,
        &truth,
        &LookSelector::Replace {
            image: 3,
            look: &other,
        },
    );
    let credential = holdout_fixture_credential(worker).await;
    let (contribution, images) = add_reference_contribution(
        worker,
        &credential,
        &dataset,
        &(0..8).collect::<Vec<_>>(),
        100,
    )
    .await;
    for image in &images {
        set_capture_month(worker, image, 3).await;
    }
    // Unqualified: the verdict is diagnostic and nothing qualified fitting reads changes.
    for _ in 0..2 {
        run_consistency(worker, &contribution).await;
        assert_eq!(
            diagnostic_verdicts(worker).await.get(&images[3]),
            Some(&DiagnosticVerdict::Quarantined)
        );
        assert!(qualified_verdicts(worker).await.is_empty());
        assert_eq!(
            image_field(worker, &images[3], "status").await.as_deref(),
            Some("pending")
        );
    }

    // Qualified: the qualified-path verdict is what qualified fitting reads.
    refit(worker).await;
    admit_qualified_realization(worker, &credential, &[]).await;
    for _ in 0..2 {
        run_consistency(worker, &contribution).await;
        let qualified = qualified_verdicts(worker).await;
        assert_eq!(
            qualified.get(&images[3]),
            Some(&DiagnosticVerdict::Quarantined)
        );
        assert_eq!(
            qualified.get(&images[0]),
            Some(&DiagnosticVerdict::Accepted)
        );
    }
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM model_calibration_versions WHERE lane = 'qualified'"
        )
        .await,
        1,
        "qualified verdicts from the seed-pin claim bootstrap the first qualified calibration"
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn experimental_native_consistency_reuses_the_exact_pool_pass() {
    use looklab_server::model_store::{self, DiagnosticImageStats, DiagnosticVerdict};
    use looklab_worker::consistency::{self, ConsistencyOutcome};
    use looklab_worker::jobs::{self, Lane};

    async fn score(
        worker: &Worker,
        contribution: &ContributionId,
        expected: ConsistencyOutcome,
    ) -> (i64, i64) {
        let job = worker
            .enqueue(
                &JobPayload::ConsistencyScore {
                    contribution_id: contribution.clone(),
                },
                -1,
            )
            .await
            .expect("enqueue experimental consistency");
        // Claim exactly this job, never drain the newly requested fit work.
        let claimed = jobs::claim(
            worker.pool(),
            worker.config().lease_seconds,
            looklab_worker::clock::now_unix(),
            Lane::Fit,
        )
        .await
        .expect("claim")
        .expect("consistency job");
        assert_eq!(claimed.id, job);
        let outcome = consistency::run(
            worker.pool(),
            worker.config(),
            contribution,
            &looklab_schema::ScopeKey::all(),
            &job,
            claimed.attempts,
        )
        .await
        .expect("experimental consistency");
        assert_eq!(outcome, expected);
        assert!(
            jobs::complete(worker.pool(), &job, claimed.attempts)
                .await
                .expect("complete consistency")
        );
        sqlx::query_as(
            "SELECT pass_id, scored_images FROM model_experimental_consistency_jobs
             WHERE job_id = ? AND attempts = ?",
        )
        .bind(job.as_str())
        .bind(claimed.attempts)
        .fetch_one(worker.pool())
        .await
        .expect("job's immutable pass and coverage")
    }

    async fn diagnostics(worker: &Worker) -> Vec<DiagnosticImageStats> {
        let mut conn = worker.pool().acquire().await.expect("connection");
        model_store::diagnostic_image_stats(&mut conn, &realization_subject())
            .await
            .expect("full diagnostic vector")
    }

    async fn fit_work(worker: &Worker) -> Vec<(String, i64)> {
        sqlx::query_as(
            "SELECT subject_key, generation FROM model_pending_work ORDER BY subject_key",
        )
        .fetch_all(worker.pool())
        .await
        .expect("pending fit generations")
    }

    let fixture = fixture_with(true, |config| {
        config.seed = 0;
        config.max_samples_per_image = 128;
    })
    .await;
    let worker = &fixture.worker;
    let config = SynthConfig {
        seed: 21,
        images: 9,
        samples_per_image: 128,
        ..SynthConfig::default()
    };
    let truth = looklab_fit::synth::truth_look(config.seed);
    let mislabel = mislabelled_look(&truth);
    let dataset = looklab_fit::synth::dataset_with(
        &config,
        &truth,
        &LookSelector::Replace {
            image: 3,
            look: &mislabel,
        },
    );
    let credential = holdout_fixture_credential(worker).await;
    let (first, first_images) =
        add_reference_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    let (second, second_images) =
        add_reference_contribution(worker, &credential, &dataset, &[4, 5, 6, 7], 200).await;
    let (excluded, excluded_images) = add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[8],
        300,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        r#"[{"key":"grain","step":1,"source":"reproduced"}]"#,
    )
    .await;
    let image_ids = fixture_image_ids(9);
    assign_image_ids(worker, &first_images, &image_ids[..4]).await;
    assign_image_ids(worker, &second_images, &image_ids[4..8]).await;
    assign_image_ids(worker, &excluded_images, &image_ids[8..]).await;
    set_capture_months(worker, &image_ids, 3).await;

    // Both realizations start from exactly the same pool and no previous pass or
    // diagnostics. The independent fit deliberately uses the other trigger.
    let independent = fork_fixture(&fixture).await;
    let before = fit_work(worker).await;
    let (pass, coverage) = score(worker, &first, ConsistencyOutcome::Experimental).await;
    assert_eq!(coverage, 4);
    let vector = diagnostics(worker).await;
    assert_eq!(
        vector
            .iter()
            .map(|stat| stat.image.as_str())
            .collect::<Vec<_>>(),
        image_ids[..8]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        "every scorable render, and no excluded render, must have a diagnostic"
    );
    assert_eq!(vector[0].verdict, DiagnosticVerdict::Accepted);
    assert_eq!(vector[3].verdict, DiagnosticVerdict::Quarantined);
    let generations = fit_work(worker).await;
    assert_ne!(before, generations, "the new quarantine requested fit work");
    assert_eq!(
        score(
            &independent.worker,
            &second,
            ConsistencyOutcome::Experimental
        )
        .await
        .1,
        4
    );
    assert_eq!(
        serde_json::to_vec(&diagnostics(&independent.worker).await).unwrap(),
        serde_json::to_vec(&vector).unwrap(),
        "independent trigger order produces the exact stored vector"
    );
    assert_eq!(fit_work(&independent.worker).await, generations);

    // A reused pass must not replace diagnostics, even with the identical
    // output in the same wall-clock second. Protect all three write operations.
    for action in ["INSERT", "UPDATE", "DELETE"] {
        sqlx::query(&format!(
            "CREATE TRIGGER test_cached_diagnostics_{action}
             BEFORE {action} ON model_diagnostic_image_stats
             BEGIN SELECT RAISE(ABORT, 'cache hit replaced diagnostics'); END"
        ))
        .execute(worker.pool())
        .await
        .expect("guard diagnostic writes on cache hits");
    }
    assert_eq!(
        score(worker, &second, ConsistencyOutcome::Experimental).await,
        (pass, 4)
    );
    assert_eq!(
        score(worker, &excluded, ConsistencyOutcome::Skipped).await,
        (pass, 0)
    );
    assert_eq!(diagnostics(worker).await, vector);
    assert_eq!(fit_work(worker).await, generations);
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM model_experimental_consistency_passes"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM model_experimental_consistency_jobs"
        )
        .await,
        3
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM contribution_images WHERE status != 'pending'"
        )
        .await,
        0
    );
    assert!(qualified_verdicts(worker).await.is_empty());
}

#[tokio::test]
async fn deferred_monochrome_stays_out_of_the_pool_and_never_scores() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (colour, _) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let (deferred, deferred_images) =
        add_contribution(worker, &credential, &dataset, &[1], 200).await;
    defer(worker, &deferred, 1_000).await;

    let pool = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &BodyId::new(BODY).expect("body"),
        &LookSlug::try_from(LOOK).expect("look"),
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools")
    .pop()
    .expect("pool");
    assert_eq!(pool.images.len(), 1);
    assert_eq!(pool.images[0].contribution.id, colour);

    worker
        .enqueue(
            &JobPayload::ConsistencyScore {
                contribution_id: deferred.clone(),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("consistency");

    let status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
        .bind(deferred.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("status");
    assert_eq!(status, "pending");
    for image in &deferred_images {
        let status: String =
            sqlx::query_scalar("SELECT status FROM contribution_images WHERE id = ?")
                .bind(image)
                .fetch_one(worker.pool())
                .await
                .expect("image status");
        assert_eq!(status, "pending");
    }
    let reputation: f64 = sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
        .bind(credential.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("reputation");
    assert_eq!(reputation, 0.5);
}

#[tokio::test]
async fn unmapped_intake_stays_out_of_weights_and_expires_only_at_its_current_deadline() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let owner = add_credential(worker, "new", 0.5).await;
    let other = add_credential(worker, "new", 0.5).await;
    add_contribution(worker, &owner, &dataset, &[0], 100).await;
    let body = BodyId::new(BODY).unwrap();
    let look = LookSlug::try_from(LOOK).unwrap();
    let before = looklab_worker::weights::inspect(worker.pool(), worker.config(), &body, &look)
        .await
        .unwrap();
    let (waiting, _) = add_contribution(worker, &other, &dataset, &[1], 200).await;
    let deadline = i64::MAX;
    sqlx::query("UPDATE contributions SET status = 'quarantined', deferred_until = ? WHERE id = ?")
        .bind(deadline)
        .bind(waiting.as_str())
        .execute(worker.pool())
        .await
        .unwrap();
    sqlx::query(
        "UPDATE contribution_images SET status = 'quarantined',
                meta = json_set(meta, '$.look.film_mode', json('{\"raw\":1536}'))
         WHERE contribution_id = ?",
    )
    .bind(waiting.as_str())
    .execute(worker.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO unmapped_contributions (contribution_id) VALUES (?)")
        .bind(waiting.as_str())
        .execute(worker.pool())
        .await
        .unwrap();
    sqlx::query("INSERT INTO deferred_expiries (id, contribution_id, due_at) VALUES (?, ?, ?)")
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(waiting.as_str())
        .bind(deadline)
        .execute(worker.pool())
        .await
        .unwrap();
    let after = looklab_worker::weights::inspect(worker.pool(), worker.config(), &body, &look)
        .await
        .unwrap();
    assert_eq!(before.images.len(), 1);
    assert_eq!(after.images.len(), 1);
    assert_eq!(after.images[0].image, before.images[0].image);
    assert_eq!(
        after.images[0].look_weight.to_bits(),
        before.images[0].look_weight.to_bits()
    );
    assert_eq!(
        after.images[0].body_weight.to_bits(),
        before.images[0].body_weight.to_bits()
    );
    assert_eq!(after.images[0].per_region, before.images[0].per_region);
    let hash: Vec<u8> = sqlx::query_scalar(
        "SELECT samples_hash FROM contribution_images WHERE contribution_id = ?",
    )
    .bind(waiting.as_str())
    .fetch_one(worker.pool())
    .await
    .unwrap();
    let path = worker.config().blobs.join(hex(&hash));
    let gc = JobPayload::BlobGc {
        contribution_id: Some(waiting.clone()),
    };
    let card = looklab_upload::CardDeclaration::user_declared(
        looklab_upload::FirmwareId::new("example-card").unwrap(),
        looklab_upload::FirmwareVersion::new("1.0.0").unwrap(),
    );
    sqlx::query("UPDATE contributions SET intent = ?, card = ? WHERE id = ?")
        .bind(ContributionIntent::Card.as_str())
        .bind(serde_json::to_string(&card).unwrap())
        .bind(waiting.as_str())
        .execute(worker.pool())
        .await
        .unwrap();
    worker
        .enqueue(
            &JobPayload::ConsistencyScore {
                contribution_id: waiting.clone(),
            },
            0,
        )
        .await
        .unwrap();
    worker.enqueue(&gc, 0).await.unwrap();
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .unwrap();
    assert!(path.exists());
    let stored = looklab_worker::db::contribution(worker.pool(), &waiting)
        .await
        .unwrap();
    assert_eq!(
        stored.status,
        looklab_worker::db::ContributionStatus::Quarantined
    );
    let reputation: f64 = sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
        .bind(other.as_str())
        .fetch_one(worker.pool())
        .await
        .unwrap();
    assert_eq!(reputation.to_bits(), 0.5_f64.to_bits());

    sqlx::query("UPDATE deferred_expiries SET due_at = 1 WHERE contribution_id = ?")
        .bind(waiting.as_str())
        .execute(worker.pool())
        .await
        .unwrap();
    worker.enqueue(&gc, 0).await.unwrap();
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .unwrap();
    assert!(!path.exists());
    let (status, retained): (String, bool) = sqlx::query_as(
        "SELECT c.status, json_type(i.meta, '$.look') IS NOT NULL
         FROM contributions c JOIN contribution_images i ON i.contribution_id = c.id
         WHERE c.id = ?",
    )
    .bind(waiting.as_str())
    .fetch_one(worker.pool())
    .await
    .unwrap();
    assert_eq!(status, "withdrawn");
    assert!(!retained);
}

#[tokio::test]
async fn pending_priority_expiry_discards_only_its_mode_evidence() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let owner = add_credential(worker, "new", 0.5).await;
    let (ordinary, _) = add_contribution(worker, &owner, &dataset, &[0], 100).await;
    let (priority, _) = add_contribution(worker, &owner, &dataset, &[1], 100).await;
    let before = looklab_worker::db::images(worker.pool(), &priority)
        .await
        .unwrap();
    let original: serde_json::Value = serde_json::from_str(&before[0].meta_json).unwrap();
    sqlx::query(
        "UPDATE contributions SET status = 'quarantined', serial_hmac = NULL,
         deferred_until = 200 WHERE id = ?",
    )
    .bind(priority.as_str())
    .execute(worker.pool())
    .await
    .unwrap();
    sqlx::query(
        "UPDATE contribution_images SET status = 'quarantined',
         meta = json_set(meta, '$.dynamic_range_priority', json('{\"mode\":1,\"strength\":2}'))
         WHERE contribution_id = ?",
    )
    .bind(priority.as_str())
    .execute(worker.pool())
    .await
    .unwrap();
    sqlx::query("INSERT INTO deferred_expiries (id, contribution_id, due_at) VALUES (?, ?, 200)")
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(priority.as_str())
        .execute(worker.pool())
        .await
        .unwrap();

    let body = BodyId::new(BODY).unwrap();
    let pool = looklab_worker::db::body_pool(worker.pool(), &body)
        .await
        .unwrap();
    assert_eq!(pool.len(), 1);
    assert_eq!(pool[0].0.id, ordinary);
    assert!(
        !looklab_worker::db::expire_deferred_contribution(worker.pool(), &priority, 199)
            .await
            .unwrap()
    );
    let held = looklab_worker::db::images(worker.pool(), &priority)
        .await
        .unwrap();
    let held_meta: serde_json::Value = serde_json::from_str(&held[0].meta_json).unwrap();
    assert!(held_meta.get("dynamic_range_priority").is_some());
    assert!(
        looklab_worker::db::expire_deferred_contribution(worker.pool(), &priority, 200)
            .await
            .unwrap()
    );
    let expired = looklab_worker::db::images(worker.pool(), &priority)
        .await
        .unwrap();
    let expired_meta: serde_json::Value = serde_json::from_str(&expired[0].meta_json).unwrap();
    assert_eq!(expired_meta, original);
    assert_eq!(
        looklab_worker::db::contribution(worker.pool(), &priority)
            .await
            .unwrap()
            .status,
        looklab_worker::db::ContributionStatus::Withdrawn
    );
    let pool = looklab_worker::db::body_pool(worker.pool(), &body)
        .await
        .unwrap();
    assert_eq!(pool.len(), 1);
    assert_eq!(pool[0].0.id, ordinary);
}

#[tokio::test]
async fn editor_exports_leave_the_pool_and_fit_weights_unchanged() {
    let control = fixture().await;
    let mixed = fixture().await;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let control_credential = add_credential(&control.worker, "new", 0.5).await;
    let mixed_credential = add_credential(&mixed.worker, "new", 0.5).await;
    let (_, control_images) =
        add_contribution(&control.worker, &control_credential, &dataset, &[0], 100).await;
    let mut editor = metadata(1);
    editor.software = Some("Adobe Photoshop Lightroom Classic 13.2 (Windows)".to_owned());
    let (mixed_contribution, rows) = insert_intake_contribution(
        &mixed.worker,
        &mixed_credential,
        &dataset,
        &[(0, metadata(0)), (1, editor)],
        100,
    )
    .await;
    assert_eq!(rows.len(), 2);
    let (camera_image, camera_status, camera_reason) = &rows[0];
    let (editor_image, editor_status, editor_reason) = &rows[1];
    assert_eq!(camera_status, "pending");
    assert!(camera_reason.is_none());
    assert_eq!(editor_status, "quarantined");
    assert!(
        editor_reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("Exported from Adobe Lightroom."))
    );
    // A row that bypassed intake is still excluded by the pool's own evidence.
    sqlx::query(
        "UPDATE contribution_images SET status = 'pending', status_reason = NULL WHERE id = ?",
    )
    .bind(editor_image)
    .execute(mixed.worker.pool())
    .await
    .expect("bypass intake status");

    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::try_from(LOOK).expect("look");
    let control_pool = looklab_worker::pool::build_all(
        control.worker.pool(),
        control.worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("control pools")
    .pop()
    .expect("control pool");
    let mixed_pool = looklab_worker::pool::build_all(
        mixed.worker.pool(),
        mixed.worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("mixed pools")
    .pop()
    .expect("mixed pool");
    assert_eq!(control_pool.images.len(), 1);
    assert_eq!(control_pool.images[0].image.id.as_str(), control_images[0]);
    assert_eq!(mixed_pool.images.len(), 1);
    assert_eq!(
        mixed_pool.images[0].image.id.as_str(),
        camera_image.as_str()
    );
    assert!(
        mixed_pool
            .images
            .iter()
            .all(|image| image.image.id.as_str() != editor_image.as_str())
    );

    let control_weights = looklab_worker::weights::inspect(
        control.worker.pool(),
        control.worker.config(),
        &body,
        &look,
    )
    .await
    .expect("control weights");
    let mixed_weights =
        looklab_worker::weights::inspect(mixed.worker.pool(), mixed.worker.config(), &body, &look)
            .await
            .expect("mixed weights");
    assert_eq!(control_weights.images.len(), 1);
    assert_eq!(mixed_weights.images.len(), 1);
    assert_eq!(
        mixed_weights.images[0].image.as_str(),
        camera_image.as_str()
    );
    let control_image = &control_weights.images[0];
    let mixed_image = &mixed_weights.images[0];
    assert!((mixed_image.look_weight - control_image.look_weight).abs() < 1.0e-12);
    assert!(
        (mixed_image.effective_look_weight - control_image.effective_look_weight).abs() < 1.0e-12
    );
    assert!((mixed_image.body_weight - control_image.body_weight).abs() < 1.0e-12);
    assert_eq!(mixed_image.per_region, control_image.per_region);

    let contribution_status: String =
        sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
            .bind(mixed_contribution.as_str())
            .fetch_one(mixed.worker.pool())
            .await
            .expect("contribution status");
    assert_eq!(contribution_status, "pending");
}

#[tokio::test]
async fn excluded_rows_never_join_duplicate_merging() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let mut editor = metadata(0);
    editor.software = Some("Adobe Photoshop Lightroom Classic 13.2 (Windows)".to_owned());
    let (_, first) =
        insert_intake_contribution(worker, &credential, &dataset, &[(0, editor.clone())], 100)
            .await;
    let (_, second) =
        insert_intake_contribution(worker, &credential, &dataset, &[(0, editor)], 200).await;
    // Both rows bypass intake, so only the merge's own evidence can exclude them.
    for row in [&first[0].0, &second[0].0] {
        sqlx::query(
            "UPDATE contribution_images SET status = 'pending', status_reason = NULL WHERE id = ?",
        )
        .bind(row.as_str())
        .execute(worker.pool())
        .await
        .expect("bypass intake status");
    }
    // A stale link on an excluded image must be cleared too.
    sqlx::query("UPDATE contribution_images SET duplicate_of = ? WHERE id = ?")
        .bind(&first[0].0)
        .bind(&second[0].0)
        .execute(worker.pool())
        .await
        .unwrap();

    looklab_worker::duplicates::run(worker.pool())
        .await
        .expect("duplicates");
    assert_eq!(image_field(worker, &first[0].0, "duplicate_of").await, None);
    assert_eq!(
        image_field(worker, &second[0].0, "duplicate_of").await,
        None
    );
}

#[tokio::test]
async fn duplicate_reconciliation_is_idempotent_and_atomic() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (first, a) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let (second, b) = add_contribution(worker, &credential, &dataset, &[0], 200).await;
    let (third, c) = add_contribution(worker, &credential, &dataset, &[0], 300).await;
    for contribution in [&first, &second, &third] {
        admit_root(worker, &credential, contribution).await;
    }
    let revision = "SELECT revision FROM root_inventory_state WHERE id = 1";
    let initial = count(worker, revision).await;
    looklab_worker::duplicates::run(worker.pool())
        .await
        .unwrap();
    assert_eq!(count(worker, revision).await, initial + 2);
    assert_eq!(image_field(worker, &a[0], "duplicate_of").await, None);
    for image in [&b[0], &c[0]] {
        assert_eq!(
            image_field(worker, image, "duplicate_of").await,
            Some(a[0].clone())
        );
    }
    looklab_worker::duplicates::run(worker.pool())
        .await
        .unwrap();
    assert_eq!(count(worker, revision).await, initial + 2);

    let (fourth, d) = add_contribution(worker, &credential, &dataset, &[0], 400).await;
    admit_root(worker, &credential, &fourth).await;
    let before_new = count(worker, revision).await;
    looklab_worker::duplicates::run(worker.pool())
        .await
        .unwrap();
    assert_eq!(count(worker, revision).await, before_new + 1);
    assert_eq!(
        image_field(worker, &d[0], "duplicate_of").await,
        Some(a[0].clone())
    );

    // Excluding the oldest render requires reselecting the representative.
    sqlx::query("UPDATE contribution_images SET status = 'quarantined' WHERE id = ?")
        .bind(&a[0])
        .execute(worker.pool())
        .await
        .unwrap();
    let before_reselect = count(worker, revision).await;
    // Force a failure after one link update. No partial reconciliation (or
    // root inventory revision) may escape the failed write transaction.
    sqlx::raw_sql(
        "CREATE TABLE duplicate_test_writes (n INTEGER NOT NULL);
         INSERT INTO duplicate_test_writes VALUES (0);
         CREATE TRIGGER duplicate_test_fail_second
         BEFORE UPDATE OF duplicate_of ON contribution_images
         BEGIN
             UPDATE duplicate_test_writes SET n = n + 1;
             SELECT CASE WHEN (SELECT n FROM duplicate_test_writes) > 1
                         THEN RAISE(ABORT, 'injected duplicate failure') END;
         END;",
    )
    .execute(worker.pool())
    .await
    .unwrap();
    assert!(
        looklab_worker::duplicates::run(worker.pool())
            .await
            .is_err()
    );
    assert_eq!(count(worker, revision).await, before_reselect);
    assert_eq!(
        count(worker, "SELECT n FROM duplicate_test_writes").await,
        0
    );
    for image in [&b[0], &c[0], &d[0]] {
        assert_eq!(
            image_field(worker, image, "duplicate_of").await,
            Some(a[0].clone())
        );
    }
    sqlx::query("DROP TRIGGER duplicate_test_fail_second")
        .execute(worker.pool())
        .await
        .unwrap();
    looklab_worker::duplicates::run(worker.pool())
        .await
        .unwrap();
    assert_eq!(count(worker, revision).await, before_reselect + 3);
    for image in [&a[0], &b[0]] {
        assert_eq!(image_field(worker, image, "duplicate_of").await, None);
    }
    for image in [&c[0], &d[0]] {
        assert_eq!(
            image_field(worker, image, "duplicate_of").await,
            Some(b[0].clone())
        );
    }

    // An ineligible contribution cannot keep its former duplicate link.
    sqlx::query("UPDATE contributions SET status = 'withdrawn' WHERE id = ?")
        .bind(third.as_str())
        .execute(worker.pool())
        .await
        .unwrap();
    let before_clear = count(worker, revision).await;
    looklab_worker::duplicates::run(worker.pool())
        .await
        .unwrap();
    assert_eq!(count(worker, revision).await, before_clear + 1);
    assert_eq!(image_field(worker, &c[0], "duplicate_of").await, None);
    assert_eq!(
        image_field(worker, &d[0], "duplicate_of").await,
        Some(b[0].clone())
    );
}

#[tokio::test]
async fn deferred_serial_links_still_merge_colour_identity() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let colour_credential = add_credential(worker, "new", 0.5).await;
    let deferred_credential = add_credential(worker, "new", 0.5).await;
    let (colour, _) = add_contribution(worker, &colour_credential, &dataset, &[0], 100).await;
    let (deferred, _) = add_contribution(worker, &deferred_credential, &dataset, &[1], 200).await;
    defer(worker, &deferred, 4_000_000_000).await;
    let hmac = vec![7_u8; 32];
    for contribution in [&colour, &deferred] {
        sqlx::query("UPDATE contributions SET serial_hmac = ? WHERE id = ?")
            .bind(hmac.as_slice())
            .bind(contribution.as_str())
            .execute(worker.pool())
            .await
            .expect("serial link");
    }

    let pool = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &BodyId::new(BODY).expect("body"),
        &LookSlug::try_from(LOOK).expect("look"),
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools")
    .pop()
    .expect("pool");
    assert_eq!(pool.images.len(), 1);
    assert_eq!(pool.images[0].contribution.id, colour);
    let a = looklab_server::admin::trust_id(&colour_credential).expect("colour credential");
    let b = looklab_server::admin::trust_id(&deferred_credential).expect("deferred credential");
    let expected = looklab_trust::EffectiveContributorId::from(std::cmp::min(a, b));
    assert_eq!(pool.images[0].contributor, expected);
}

fn copy_body_files(source: &Path, destination: &Path) {
    std::fs::create_dir_all(destination.join("bodies")).expect("snapshot bodies");
    for name in ["fujifilm-x-t5.body.yaml", "fujifilm-x-t5.yaml"] {
        std::fs::copy(
            source.join("bodies").join(name),
            destination.join("bodies").join(name),
        )
        .expect("snapshot body file");
    }
}

fn write_snapshot_manifest(root: &Path, version: u64) -> String {
    let files = ["fujifilm-x-t5.body.yaml", "fujifilm-x-t5.yaml"]
        .into_iter()
        .map(|name| {
            (
                format!("bodies/{name}"),
                std::fs::read(root.join("bodies").join(name)).expect("snapshot file"),
            )
        })
        .collect::<Vec<_>>();
    let hash = looklab_schema::content_hash(&files);
    let manifest = looklab_schema::SnapshotManifest {
        version,
        content_hash: hash.clone(),
    };
    std::fs::write(
        root.join(looklab_schema::SNAPSHOT_MANIFEST),
        serde_json::to_vec(&manifest).expect("manifest json"),
    )
    .expect("snapshot manifest");
    hash
}

#[tokio::test]
async fn a_pool_pins_the_community_snapshot_it_loaded() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let _ = add_contribution(worker, &credential, &dataset, &[0], 100).await;

    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let v5 = worker.config().snapshot_dir.join("v5");
    copy_body_files(&shipped, &v5);
    let hash = write_snapshot_manifest(&v5, 5);
    sqlx::query(
        "INSERT INTO community_snapshot_activation
         (id, version, content_hash, activated_at)
         VALUES (1, 5, ?, 0)",
    )
    .bind(hash)
    .execute(worker.pool())
    .await
    .expect("activation");
    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::try_from(LOOK).expect("look");
    let pool = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools")
    .pop()
    .expect("pool");
    assert_eq!(pool.images.len(), 1);
    assert_eq!(pool.snapshot_version.get(), 5);
    assert_eq!(
        pool.data
            .load(&body)
            .expect("pinned data")
            .body
            .mapping_status,
        looklab_schema::MappingStatus::Provisional
    );

    // A snapshot activated after the pool was built moves neither the recorded
    // version nor the schemas a release reads.
    let later = worker.config().snapshot_dir.join("v6");
    copy_body_files(&shipped, &later);
    let body_path = later.join("bodies/fujifilm-x-t5.body.yaml");
    let text = std::fs::read_to_string(&body_path).expect("body file");
    std::fs::write(
        &body_path,
        text.replace(
            "mapping_status: provisional",
            "mapping_status: fixture_backed",
        ),
    )
    .expect("updated body file");

    let (active, root) = looklab_worker::body::published_snapshot(worker.pool(), worker.config())
        .await
        .expect("active snapshot");
    assert_eq!(active, 5);
    assert_eq!(
        looklab_worker::body::DataDir::new(root)
            .load(&body)
            .expect("active data")
            .body
            .mapping_status,
        looklab_schema::MappingStatus::Provisional
    );
    assert_eq!(pool.snapshot_version.get(), 5);
    assert_eq!(
        pool.data
            .load(&body)
            .expect("pinned data")
            .body
            .mapping_status,
        looklab_schema::MappingStatus::Provisional
    );
}

#[tokio::test]
async fn deferred_expiry_releases_one_reference_and_keeps_a_shared_blob() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (colour, _) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let (deferred, _) = add_contribution(worker, &credential, &dataset, &[0], 200).await;
    defer(worker, &deferred, 0).await;
    let hash: Vec<u8> = sqlx::query_scalar(
        "SELECT samples_hash FROM contribution_images WHERE contribution_id = ?",
    )
    .bind(deferred.as_str())
    .fetch_one(worker.pool())
    .await
    .expect("hash");
    let path = worker.config().blobs.join(hex(&hash));
    assert!(path.exists());
    assert_eq!(
        count(worker, "SELECT ref_count FROM blobs LIMIT 1").await,
        2
    );

    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(deferred.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("expiry");

    assert!(path.exists());
    assert_eq!(
        count(worker, "SELECT ref_count FROM blobs LIMIT 1").await,
        1
    );
    let status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
        .bind(deferred.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("deferred status");
    assert_eq!(status, "withdrawn");
    let expiry: String =
        sqlx::query_scalar("SELECT status FROM deferred_expiries WHERE contribution_id = ?")
            .bind(deferred.as_str())
            .fetch_one(worker.pool())
            .await
            .expect("expiry status");
    assert_eq!(expiry, "deleted");
    let colour_status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
        .bind(colour.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("colour status");
    assert_eq!(colour_status, "pending");

    withdraw(worker, &colour, &credential).await;
    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(colour.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("withdrawal");
    assert!(!path.exists());
    assert_eq!(count(worker, "SELECT COUNT(*) FROM blobs").await, 0);
}

#[tokio::test]
async fn blob_gc_keeps_a_live_reservation_and_sweeps_it_after_expiry() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (contribution, _) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let hash: Vec<u8> = sqlx::query_scalar(
        "SELECT samples_hash FROM contribution_images WHERE contribution_id = ?",
    )
    .bind(contribution.as_str())
    .fetch_one(worker.pool())
    .await
    .expect("hash");
    let path = worker.config().blobs.join(hex(&hash));
    sqlx::query(
        "INSERT INTO blob_staging (attempt_id, hash, staged_at, expires_at) VALUES (?, ?, 0, ?)",
    )
    .bind(ContributionId::new().as_str())
    .bind(hash.as_slice())
    .bind(looklab_worker::clock::now_unix() + 600)
    .execute(worker.pool())
    .await
    .expect("reservation");

    withdraw(worker, &contribution, &credential).await;
    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(contribution.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("gc");

    assert!(path.exists());
    assert_eq!(count(worker, "SELECT COUNT(*) FROM blobs").await, 0);
    assert_eq!(count(worker, "SELECT COUNT(*) FROM blob_staging").await, 1);

    sqlx::query("UPDATE blob_staging SET expires_at = 0")
        .execute(worker.pool())
        .await
        .expect("expire");
    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: None,
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("sweep");

    assert!(!path.exists());
    assert_eq!(count(worker, "SELECT COUNT(*) FROM blob_staging").await, 0);
}

#[tokio::test]
async fn blob_gc_sweeps_expired_staging_without_a_withdrawal() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let expired = [7u8; 32];
    let live = [8u8; 32];
    for hash in [&expired, &live] {
        std::fs::write(worker.config().blobs.join(hex(hash)), b"blob").expect("blob file");
    }
    for (hash, expires_at) in [
        (&expired, 0),
        (&live, looklab_worker::clock::now_unix() + 600),
    ] {
        sqlx::query(
            "INSERT INTO blob_staging (attempt_id, hash, staged_at, expires_at) VALUES (?, ?, 0, ?)",
        )
        .bind(ContributionId::new().as_str())
        .bind(hash.as_slice())
        .bind(expires_at)
        .execute(worker.pool())
        .await
        .expect("reservation");
    }

    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: None,
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("sweep");

    assert!(!worker.config().blobs.join(hex(&expired)).exists());
    assert!(worker.config().blobs.join(hex(&live)).exists());
    assert_eq!(count(worker, "SELECT COUNT(*) FROM blob_staging").await, 1);
}

#[tokio::test]
async fn blob_gc_keeps_files_named_by_fixtures_and_version_manifests() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let credential = add_credential(worker, "new", 0.5).await;
    let fixture_hash = [9u8; 32];
    let artifact_hash = [10u8; 32];
    for hash in [&fixture_hash, &artifact_hash] {
        std::fs::write(worker.config().blobs.join(hex(hash)), b"blob").expect("blob file");
        sqlx::query(
            "INSERT INTO blob_staging (attempt_id, hash, staged_at, expires_at) VALUES (?, ?, 0, 0)",
        )
        .bind(ContributionId::new().as_str())
        .bind(hash.as_slice())
        .execute(worker.pool())
        .await
        .expect("reservation");
    }
    sqlx::query(
        "INSERT INTO fixture_uploads (sha256, credential_id, file, size, created_at)
         VALUES (?, ?, 'donated.raf', 1, 0)",
    )
    .bind(fixture_hash.as_slice())
    .bind(credential.as_str())
    .execute(worker.pool())
    .await
    .expect("fixture upload");
    let version_id = uuid::Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO look_versions (id, look, version, status, changelog, created_at)
         VALUES (?, ?, 1, 'published', '', 0)",
    )
    .bind(&version_id)
    .bind(LOOK)
    .execute(worker.pool())
    .await
    .expect("look version");
    sqlx::query(
        "INSERT INTO version_manifests (look_version_id, artifacts, created_at) VALUES (?, ?, 0)",
    )
    .bind(&version_id)
    .bind(format!(
        r#"[{{"name":"look.looklab","sha256":"{}"}}]"#,
        hex(&artifact_hash)
    ))
    .execute(worker.pool())
    .await
    .expect("version manifest");

    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: None,
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("sweep");

    assert!(worker.config().blobs.join(hex(&fixture_hash)).exists());
    assert!(worker.config().blobs.join(hex(&artifact_hash)).exists());
    assert_eq!(count(worker, "SELECT COUNT(*) FROM blob_staging").await, 0);
}

#[tokio::test]
async fn blob_gc_removes_interrupted_temporary_writes() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let stale = worker.config().blobs.join(".deadbeef.1.1.tmp");
    let fresh = worker.config().blobs.join(".deadbeef.2.2.tmp");
    std::fs::write(&stale, b"partial").expect("stale temporary");
    std::fs::write(&fresh, b"partial").expect("fresh temporary");
    std::fs::File::options()
        .write(true)
        .open(&stale)
        .expect("open stale")
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(7_200))
        .expect("modify stale");

    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: None,
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("sweep");

    assert!(!stale.exists());
    assert!(fresh.exists());
}

#[tokio::test]
async fn a_released_image_is_not_released_again_by_expiry() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (colour, _) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let (deferred, _) = add_contribution(worker, &credential, &dataset, &[0], 200).await;
    defer(worker, &deferred, 0).await;
    sqlx::query("DELETE FROM deferred_expiries WHERE contribution_id = ?")
        .bind(deferred.as_str())
        .execute(worker.pool())
        .await
        .expect("clear expiry");
    let hash: Vec<u8> = sqlx::query_scalar(
        "SELECT samples_hash FROM contribution_images WHERE contribution_id = ?",
    )
    .bind(deferred.as_str())
    .fetch_one(worker.pool())
    .await
    .expect("hash");
    let path = worker.config().blobs.join(hex(&hash));

    withdraw(worker, &deferred, &credential).await;
    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(deferred.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("withdrawal");
    assert_eq!(
        count(worker, "SELECT ref_count FROM blobs LIMIT 1").await,
        1
    );

    sqlx::query(
        "INSERT INTO deferred_expiries (id, contribution_id, due_at, status)
         VALUES (?, ?, 0, 'pending')",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(deferred.as_str())
    .execute(worker.pool())
    .await
    .expect("expiry");
    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(deferred.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("expiry retry");

    assert!(path.exists());
    assert_eq!(
        count(worker, "SELECT ref_count FROM blobs LIMIT 1").await,
        1
    );
    let colour_status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
        .bind(colour.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("colour status");
    assert_eq!(colour_status, "pending");
}

#[tokio::test]
async fn withdrawing_a_deferred_contribution_cancels_its_expiry() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (colour, _) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let (deferred, _) = add_contribution(worker, &credential, &dataset, &[0], 200).await;
    defer(worker, &deferred, 1_000).await;
    let hash: Vec<u8> = sqlx::query_scalar(
        "SELECT samples_hash FROM contribution_images WHERE contribution_id = ?",
    )
    .bind(deferred.as_str())
    .fetch_one(worker.pool())
    .await
    .expect("hash");
    let path = worker.config().blobs.join(hex(&hash));

    withdraw(worker, &deferred, &credential).await;
    worker
        .enqueue(
            &JobPayload::BlobGc {
                contribution_id: Some(deferred.clone()),
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("withdrawal");

    assert!(path.exists());
    assert_eq!(
        count(worker, "SELECT ref_count FROM blobs LIMIT 1").await,
        1
    );
    let expiry: String =
        sqlx::query_scalar("SELECT status FROM deferred_expiries WHERE contribution_id = ?")
            .bind(deferred.as_str())
            .fetch_one(worker.pool())
            .await
            .expect("expiry status");
    assert_eq!(expiry, "deleted");
    let colour_status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
        .bind(colour.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("colour status");
    assert_eq!(colour_status, "pending");
}

#[tokio::test]
async fn deferred_recipe_and_card_rows_are_not_scored_or_verified() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (recipe, _) = add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[0],
        100,
        ContributionKind::Library,
        ContributionIntent::Recipe,
        Some(LOOK),
        "[]",
    )
    .await;
    defer(worker, &recipe, 1_000).await;
    let (card, _) = insert_contribution(
        worker,
        &credential,
        &dataset,
        &[0],
        200,
        ContributionKind::Rerender,
        ContributionIntent::Card,
        None,
        "[]",
        None,
        None,
    )
    .await;
    defer(worker, &card, 1_000).await;

    worker
        .enqueue(&JobPayload::Bounties, 0)
        .await
        .expect("enqueue bounties");
    worker
        .enqueue(&JobPayload::CardVerification, 0)
        .await
        .expect("enqueue cards");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("jobs");

    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM recipe_observations").await,
        0
    );
    assert_eq!(count(worker, "SELECT COUNT(*) FROM bounties").await, 0);
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM card_verifications").await,
        0
    );
    for contribution in [&recipe, &card] {
        let status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
            .bind(contribution.as_str())
            .fetch_one(worker.pool())
            .await
            .expect("status");
        assert_eq!(status, "pending");
    }
}

#[tokio::test]
async fn withdrawal_is_terminal_for_automated_status_writes() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "new", 0.5).await;
    let (contribution, images) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    sqlx::query("UPDATE contributions SET status = 'withdrawn' WHERE id = ?")
        .bind(contribution.as_str())
        .execute(worker.pool())
        .await
        .expect("withdraw");
    let applied = looklab_worker::db::set_contribution_status(
        worker.pool(),
        &contribution,
        looklab_worker::db::ContributionOutcome::Accepted,
    )
    .await
    .expect("status write");
    assert!(!applied);
    let status: String = sqlx::query_scalar("SELECT status FROM contributions WHERE id = ?")
        .bind(contribution.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("status");
    assert_eq!(status, "withdrawn");

    let image = looklab_worker::db::ImageId::parse(&images[0]).expect("image id");
    let wrote = looklab_worker::db::write_image_stats(
        worker.pool(),
        &image,
        &looklab_worker::db::ImageStatsWrite {
            rms_de: Some(0.0),
            z: Some(0.0),
            reason: None,
            weight_components: None,
            status: looklab_worker::db::ImageOutcome::Accepted,
            status_reason: None,
        },
    )
    .await
    .expect("stats write");
    assert!(!wrote);
    assert_eq!(
        image_field(worker, &images[0], "status").await.as_deref(),
        Some("pending")
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn an_unchanged_pool_does_not_allocate_another_version() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    add_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    refit(worker).await;
    refit(worker).await;
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        1
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn reputation_is_applied_once_per_release() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, uploaded) =
        add_reference_contribution(worker, &credential, &dataset, &[0, 1, 2, 3, 4, 5], 100).await;
    let images = fixture_image_ids(6);
    assign_image_ids(worker, &uploaded, &images).await;

    // An experimental release earns no reputation.
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM release_reputation_applied WHERE look = 'classic-chrome'",
        )
        .await,
        0
    );
    assert_eq!(reputation_of(worker, &credential).await, 1.2);

    admit_qualified_realization(worker, &credential, &images).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM release_reputation_applied WHERE look = 'classic-chrome' AND version = 2",
        )
        .await,
        1
    );
    let applied = reputation_of(worker, &credential).await;
    for value in [0.4, 0.9] {
        let mut tx = worker.pool().begin().await.expect("tx");
        let replayed =
            looklab_worker::db::apply_reputation_once(&mut tx, LOOK, 2, &credential, value, 0)
                .await
                .expect("replay");
        tx.commit().await.expect("commit");
        assert!(!replayed);
    }
    assert!((reputation_of(worker, &credential).await - applied).abs() < 1e-9);
}

#[cfg(feature = "integration")]
async fn reputation_of(worker: &Worker, credential: &CredentialId) -> f64 {
    sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
        .bind(credential.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("reputation")
}

#[tokio::test]
async fn non_tolerated_spatial_settings_exclude_every_image() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "seeder", 1.2).await;
    add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[0, 1],
        100,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        r#"[{"key":"clarity","step":2,"source":"reproduced"}]"#,
    )
    .await;
    refit_once(worker, &[BodyId::new(BODY).expect("body")]).await;
    let body = looklab_upload::BodyId::new(BODY).expect("body");
    let look = looklab_upload::LookSlug::new(LOOK).expect("look");
    let pools = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools");
    let images: Vec<_> = pools.iter().flat_map(|pool| pool.images.iter()).collect();
    assert_eq!(images.len(), 2);
    let clarity = looklab_schema::ControlKey::new("clarity").expect("control");
    for image in images {
        let looklab_worker::pool::EvidenceEligibility::Ineligible(blockers) = &image.eligibility
        else {
            panic!("clarity image is eligible");
        };
        assert!(
            blockers.contains(
                &looklab_worker::pool::EvidenceBlocker::SpatialNotTolerated {
                    control: clarity.clone(),
                }
            ),
            "{blockers:?}"
        );
    }
    assert_eq!(count(worker, "SELECT COUNT(*) FROM look_versions").await, 0);
}

#[tokio::test]
async fn pool_conversion_keeps_enum_settings_typed() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "seeder", 1.2).await;
    add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[0],
        100,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        r#"[{"key":"dynamic_range","step":1,"source":"reproduced"},
            {"key":"grain","step":0,"source":"reproduced"},
            {"key":"highlight_tone","step":4,"source":"reproduced"}]"#,
    )
    .await;

    let body = looklab_upload::BodyId::new(BODY).expect("body");
    let look = looklab_upload::LookSlug::new(LOOK).expect("look");
    let pool = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools")
    .pop()
    .expect("pool");
    let image = pool.images.first().expect("pooled image");
    let grain = looklab_schema::ControlKey::new("grain").expect("grain");
    assert_eq!(
        image.settings.get(&grain),
        Some(&looklab_model::realization::ControlValue::Enum(
            looklab_schema::EnumValue::new("off").expect("off")
        )),
        "the default grain setting must stay the enum value the tolerance check reads"
    );
    let tone = looklab_schema::ControlKey::new("highlight_tone").expect("highlight tone");
    assert_eq!(
        image.settings.get(&tone),
        Some(&looklab_model::realization::ControlValue::Step(4)),
    );
    assert_eq!(image.exposure_mode.0, 1, "DR200 is exposure mode 1");
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_re_anchor_moves_the_reference_version() {
    if std::env::var_os("RUST_LOG").is_some() {
        let _ = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::INFO)
            .with_ansi(false)
            .with_test_writer()
            .try_init();
    }
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    add_contribution(
        worker,
        &credential,
        &dataset,
        &(0..4).collect::<Vec<_>>(),
        100,
    )
    .await;
    refit(worker).await;

    let look = LookSlug::try_from(LOOK.to_owned()).expect("look");
    let restored = looklab_server::admin::revert(
        worker.pool(),
        &worker.config().blobs,
        looklab_trust::Actor::Cli,
        &look,
        1,
        &[],
        "republish for the anchor change",
    )
    .await
    .expect("republish");
    assert_eq!(restored.new_version, 2);
    assert!(restored.refit_queued);
    looklab_server::admin::reanchor(
        worker.pool(),
        looklab_trust::Actor::Cli,
        &look,
        restored.new_version,
        "new root session",
    )
    .await
    .expect("re-anchor");

    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("refit after re-anchor");
    if std::env::var_os("LOOKLAB_DUMP_STATE").is_some() {
        dump_state(worker, "re-anchor").await;
    }
    let versions = count(
        worker,
        "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
    )
    .await;
    let failures = count(worker, "SELECT COUNT(*) FROM gate_failures").await;
    let report: Option<String> =
        sqlx::query_scalar("SELECT report FROM gate_failures ORDER BY created_at DESC LIMIT 1")
            .fetch_optional(worker.pool())
            .await
            .expect("report");
    let path = fixture
        .site
        .join(format!("data/looks/{LOOK}/3.0.0/release.json"));
    assert!(
        path.exists(),
        "versions {versions}, gate failures {failures}, report {report:?}"
    );
    let release = read_release(&fixture, 3);
    assert_eq!(release.anchor, 2);
}

#[tokio::test]
async fn regional_weights_reach_the_samples_and_down_weighting_halves_the_image() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 3,
        samples_per_image: 400,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "seeder", 1.2).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0, 1, 2], 100).await;
    let body = looklab_upload::BodyId::new(BODY).expect("body");
    let look = looklab_upload::LookSlug::new(LOOK).expect("look");
    let report = looklab_worker::weights::inspect(worker.pool(), worker.config(), &body, &look)
        .await
        .expect("weights");
    assert_eq!(report.images.len(), 3);
    for image in &report.images {
        assert!(
            image.per_region.len() > 1,
            "an image spanning one region cannot show a regional allocation"
        );
        let sum: f64 = image.per_region.values().sum();
        assert!((sum - image.look_weight).abs() < 1.0e-9);
        assert_eq!(image.sample_trust.len(), 400);
        assert_eq!(image.sample_regions.len(), 400);
        let mut counts: std::collections::HashMap<_, usize> = std::collections::HashMap::new();
        for region in image.sample_regions.iter().flatten() {
            *counts.entry(*region).or_insert(0) += 1;
        }
        for (index, region) in image.sample_regions.iter().enumerate() {
            let Some(region) = region else {
                assert_eq!(image.sample_trust[index], 0.0);
                continue;
            };
            let clean = image.per_region.get(region).copied().unwrap_or(0.0)
                * image.sample_trust.len() as f64
                / (image.look_weight * counts.get(region).copied().unwrap_or(0) as f64);
            assert!(
                (f64::from(image.sample_trust[index]) - clean).abs() < 1.0e-6,
                "sample {index} in {region:?}: {} vs {clean}",
                image.sample_trust[index]
            );
        }
        let mean: f64 = image
            .sample_trust
            .iter()
            .map(|value| f64::from(*value))
            .sum::<f64>()
            / 400.0;
        assert!((mean - 1.0).abs() < 1.0e-3, "mean multiplier {mean}");
    }

    let target = report
        .images
        .iter()
        .find(|image| image.image.as_str() == images[1])
        .expect("tracked image");
    let before = target.effective_look_weight;
    sqlx::query("UPDATE contribution_images SET status = 'down_weighted' WHERE id = ?")
        .bind(&images[1])
        .execute(worker.pool())
        .await
        .expect("down-weight");
    let report = looklab_worker::weights::inspect(worker.pool(), worker.config(), &body, &look)
        .await
        .expect("weights");
    let after = report
        .images
        .iter()
        .find(|image| image.image.as_str() == images[1])
        .expect("tracked image")
        .effective_look_weight;
    assert!((after - before * looklab_worker::weights::DOWN_WEIGHT_FACTOR).abs() < 1.0e-12);
}

#[cfg(feature = "integration")]
async fn add_split_evidence(worker: &Worker) -> looklab_worker::db::ImageId {
    const CAPTURES_PER_VERSION: usize = 9;
    let config = SynthConfig {
        seed: 21,
        images: 2 * CAPTURES_PER_VERSION,
        samples_per_image: 100,
        ..SynthConfig::default()
    };
    let truth = looklab_fit::synth::truth_look(config.seed);
    let shifted = looklab_fit::hierarchical::firmware_look(&truth, [0.0, 0.35]);
    let base = looklab_fit::synth::dataset(&config);
    let minority =
        looklab_fit::synth::dataset_with(&config, &shifted, &LookSelector::Single(&shifted));
    let credential = holdout_fixture_credential(worker).await;
    let (old, old_images) = add_contribution(
        worker,
        &credential,
        &base,
        &(0..CAPTURES_PER_VERSION).collect::<Vec<_>>(),
        100,
    )
    .await;
    let (new, new_images) = add_contribution(
        worker,
        &credential,
        &minority,
        &(CAPTURES_PER_VERSION..config.images).collect::<Vec<_>>(),
        200,
    )
    .await;
    let ids: [String; 2 * CAPTURES_PER_VERSION] =
        std::array::from_fn(|index| uuid::Uuid::from_u128(index as u128 + 1).to_string());
    let (old_ids, new_ids) = ids.split_at(CAPTURES_PER_VERSION);
    assign_image_ids(worker, &old_images, old_ids).await;
    assign_image_ids(worker, &new_images, new_ids).await;
    for (contribution, firmware) in [(&old, "1.50"), (&new, "1.60")] {
        sqlx::query("UPDATE contributions SET firmware_version = ? WHERE id = ?")
            .bind(firmware)
            .bind(contribution.as_str())
            .execute(worker.pool())
            .await
            .expect("firmware");
    }
    looklab_worker::db::ImageId::parse(&new_ids[0]).expect("image id")
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_firmware_split_opens_a_worker_proposal_with_evidence() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    add_split_evidence(worker).await;
    refit_once(worker, &[BodyId::new(BODY).expect("body")]).await;

    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM proposals WHERE origin = 'worker' AND type = 'epoch_split'",
        )
        .await,
        1
    );
    let (evidence,): (String,) = sqlx::query_as(
        "SELECT evidence FROM proposals WHERE origin = 'worker' AND type = 'epoch_split'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("evidence");
    let evidence: serde_json::Value = serde_json::from_str(&evidence).expect("evidence json");
    assert!(
        evidence["p_value"].as_f64().expect("p") < 0.001,
        "{evidence}"
    );
    assert!(
        evidence["effect_de"].as_f64().expect("effect") >= 1.0,
        "{evidence}"
    );
    assert_eq!(evidence["images_from"].as_u64(), Some(9));
    assert_eq!(evidence["images_to"].as_u64(), Some(9));
    assert_eq!(evidence["target_version"].as_u64(), Some(1));
    assert_eq!(evidence["realization"]["epoch"].as_u64(), Some(1));
    assert_eq!(evidence["realization"]["native_sim"].as_str(), Some(SIM));
    assert!(evidence["sources"]["fitter"].as_str().is_some());
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM audit_log WHERE type = 'proposal_opened'",
        )
        .await,
        1
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn one_firmware_version_does_not_open_a_split_proposal() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    add_split_evidence(worker).await;
    sqlx::query(
        "UPDATE contributions SET firmware_version = '1.50' WHERE firmware_version = '1.60'",
    )
    .execute(worker.pool())
    .await
    .expect("firmware");
    refit_once(worker, &[BodyId::new(BODY).expect("body")]).await;

    assert_eq!(family_head_version(worker, LOOK).await, Some(1));

    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM proposals WHERE origin = 'worker' AND type = 'epoch_split'",
        )
        .await,
        0
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_quarantined_row_does_not_enter_a_split_proposal() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let image = add_split_evidence(worker).await;
    sqlx::query("UPDATE contribution_images SET status = 'quarantined' WHERE id = ?")
        .bind(image.as_str())
        .execute(worker.pool())
        .await
        .expect("quarantine");
    refit_once(worker, &[BodyId::new(BODY).expect("body")]).await;

    let (evidence,): (String,) = sqlx::query_as(
        "SELECT evidence FROM proposals WHERE origin = 'worker' AND type = 'epoch_split'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("evidence");
    let evidence: serde_json::Value = serde_json::from_str(&evidence).expect("evidence json");
    assert_eq!(evidence["images_from"].as_u64(), Some(9));
    assert_eq!(evidence["images_to"].as_u64(), Some(8));
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn an_uncertified_calibration_publishes_nothing_and_resumes_when_due() {
    let fixture = fixture_with(true, |config| {
        config.sweep_budget = Some(25_000.0);
    })
    .await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0, 1], 100).await;
    set_capture_month(worker, &images[0], 3).await;
    set_capture_month(worker, &images[1], 1).await;

    let started = looklab_worker::clock::now_unix();
    refit(worker).await;
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        0
    );
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM model_calibration_versions").await,
        0
    );
    let (before, retry): (String, i64) = sqlx::query_as(
        "SELECT input_digest, next_due FROM model_calibration_schedule
         WHERE active = 1 AND waiting_reason = 'uncertified' AND checkpoint IS NOT NULL",
    )
    .fetch_one(worker.pool())
    .await
    .expect("resumable calibration checkpoint");
    assert!(retry > started && retry <= looklab_worker::clock::now_unix() + 60);

    let mut resumed_config = worker.config().clone();
    resumed_config.sweep_budget = None;
    let resumed = Worker::open(resumed_config).await.expect("worker");
    sqlx::query("UPDATE model_calibration_schedule SET next_due = 0 WHERE active = 1")
        .execute(resumed.pool())
        .await
        .expect("advance to the next scheduled release");
    resumed
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("scheduled retry");
    let after: String = sqlx::query_scalar(
        "SELECT input_digest FROM model_calibration_schedule
         WHERE active = 1 AND waiting_reason IS NULL AND checkpoint IS NULL",
    )
    .fetch_one(resumed.pool())
    .await
    .expect("certified calibration");
    assert_eq!(
        before, after,
        "a larger work budget must not change the calibration inputs"
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        1
    );
    assert!(read_release(&fixture, 1).converged);
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM model_fit_attempts
             WHERE subject_key = 'shared_family:classic-chrome'",
        )
        .await,
        0
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM model_fit_holds WHERE status = 'pending'",
        )
        .await,
        0
    );
}

#[tokio::test]
async fn a_family_fit_without_progress_stops_after_one_attempt() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0, 1], 100).await;
    for image in images {
        set_capture_month(worker, &image, 3).await;
    }
    let now = looklab_worker::clock::now_unix();
    worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: vec![BodyId::new(BODY).unwrap()],
            },
            now,
        )
        .await
        .unwrap();
    for _ in 0..DRAIN_JOBS {
        if worker.run_once().await.unwrap().is_none()
            || count(worker, "SELECT COUNT(*) FROM model_calibration_versions").await > 0
        {
            break;
        }
    }
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM model_calibration_versions").await,
        1
    );
    let mut limited = worker.config().clone();
    limited.sweep_budget = Some(1.0);
    let worker = &Worker::open(limited).await.unwrap();
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .unwrap();
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM jobs WHERE kind = 'family_update'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        0
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM jobs WHERE kind = 'family_update' AND status = 'queued'"
        )
        .await,
        0,
    );
    let catalog = looklab_schema::ManualCatalog {
        catalog_version: looklab_schema::MANUAL_CATALOG_VERSION,
        cameras: Vec::new(),
    };
    let queue =
        looklab_server::admin::mod_queue(worker.pool(), looklab_server::Tier::Seeder, &catalog)
            .await
            .expect("moderation queue");
    assert_eq!(queue.numerical_blockers.len(), 1);
    assert_eq!(
        queue.numerical_blockers[0].kind,
        looklab_server::model_store::NumericalBlocker::Family
    );
    let notice = &queue.numerical_blockers[0];
    let failure = notice.failure.as_ref().expect("failing block certificate");
    assert_eq!(
        failure.block,
        looklab_schema::NumericalBlock::Body(BodyId::new(BODY).unwrap())
    );
    assert_eq!(
        failure.report.certificate,
        looklab_schema::StationarityCertificate::Unresolved {
            termination: looklab_schema::CertificateTermination::WorkLimit,
        }
    );
    assert_eq!(notice.added_evidence.len(), 1);
}

#[tokio::test]
async fn a_calibration_without_progress_waits_for_changed_inputs() {
    let fixture = fixture_with(true, |config| config.sweep_budget = Some(1.0)).await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 3,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0, 1], 100).await;
    for image in images {
        set_capture_month(worker, &image, 3).await;
    }
    refit(worker).await;
    let (blocked, due, resumable): (i64, i64, bool) = sqlx::query_as(
        "SELECT b.blocked_at, s.next_due, s.checkpoint IS NOT NULL
         FROM model_numerical_blockers b JOIN model_calibration_schedule s ON s.scope = b.scope
         WHERE b.kind = 'calibration' AND s.active = 1",
    )
    .fetch_one(worker.pool())
    .await
    .expect("stalled calibration persisted a blocker");
    assert!(!resumable);
    assert!(due > blocked + 60);
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM model_calibration_versions").await,
        0
    );
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .unwrap();
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM jobs WHERE kind = 'calibration_release'"
        )
        .await,
        1
    );

    let (_, images) = add_contribution(worker, &credential, &dataset, &[2], 200).await;
    set_capture_month(worker, &images[0], 4).await;
    looklab_server::model_store::note_fit_evidence(
        &mut worker.pool().acquire().await.unwrap(),
        &looklab_schema::BodyRealizationId {
            body: BodyId::new(BODY).unwrap(),
            epoch: looklab_schema::ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new(SIM).unwrap(),
        },
        Some(&looklab_schema::LookId::new(LOOK).unwrap()),
        200,
    )
    .await
    .unwrap();
    refit(worker).await;
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM jobs WHERE kind = 'calibration_release'"
        )
        .await,
        2
    );
}

async fn holdout_fixture_credential(worker: &Worker) -> CredentialId {
    insert_credential(
        worker,
        CredentialId::try_from("00000000-0000-4000-8000-000000000002".to_owned()).unwrap(),
        "seeder",
        1.2,
    )
    .await
}

#[cfg(feature = "integration")]
async fn set_capture_months(worker: &Worker, images: &[String], month: u8) {
    for image in images {
        set_capture_month(worker, image, month).await;
    }
}

#[cfg(feature = "integration")]
async fn note_native_fixture_arrival(worker: &Worker) {
    looklab_server::model_store::note_fit_evidence(
        &mut worker.pool().acquire().await.unwrap(),
        &looklab_schema::BodyRealizationId {
            body: BodyId::new(BODY).unwrap(),
            epoch: looklab_schema::ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new(SIM).unwrap(),
        },
        Some(&looklab_schema::LookId::new(LOOK).unwrap()),
        looklab_worker::clock::now_unix(),
    )
    .await
    .unwrap();
}

async fn set_capture_month(worker: &Worker, image: &str, month: u8) {
    sqlx::query(
        "UPDATE contribution_images SET meta = json_set(meta, '$.capture_month',
         json_object('year', 2024, 'month', ?)) WHERE id = ?",
    )
    .bind(i64::from(month))
    .bind(image)
    .execute(worker.pool())
    .await
    .unwrap();
}

#[tokio::test]
async fn two_holdout_units_with_one_reserved_capture_keep_the_request() {
    let fixture = fixture_with(true, |config| {
        config.sweep_budget = Some(1.0);
    })
    .await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 400,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    set_capture_month(worker, &images[0], 3).await;
    refit_once(worker, &[BodyId::new(BODY).unwrap()]).await;
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        0
    );
    let observed: Option<i64> = sqlx::query_scalar(
        "SELECT observed_groups FROM model_active_evidence_requests
         WHERE subject_key = 'shared_family:classic-chrome'
           AND request_kind = 'missing_independent_captures'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("family capture request");
    assert_eq!(observed, Some(1));
    let detail: String = sqlx::query_scalar(
        "SELECT detail FROM model_active_evidence_requests
         WHERE subject_key = 'shared_family:classic-chrome'
           AND request_kind = 'missing_independent_captures'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("family request text");
    assert!(detail.contains("Fujifilm X-T5"), "{detail}");
    assert!(!detail.contains("fujifilm/x-t5"), "{detail}");

    let (_, images) = add_contribution(worker, &credential, &dataset, &[1], 101).await;
    set_capture_month(worker, &images[0], 1).await;
    looklab_server::model_store::note_fit_evidence(
        &mut worker.pool().acquire().await.unwrap(),
        &looklab_schema::BodyRealizationId {
            body: BodyId::new(BODY).unwrap(),
            epoch: looklab_schema::ControlEpochId::new(1),
            native_sim: looklab_schema::SimKey::new(SIM).unwrap(),
        },
        Some(&looklab_schema::LookId::new(LOOK).unwrap()),
        101,
    )
    .await
    .unwrap();
    refit_once(worker, &[BodyId::new(BODY).unwrap()]).await;
    let observed: Option<i64> = sqlx::query_scalar(
        "SELECT observed_groups FROM model_active_evidence_requests
         WHERE subject_key = 'shared_family:classic-chrome'
           AND request_kind = 'missing_independent_captures'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("one reserved capture still needs independent evidence");
    assert_eq!(observed, Some(2));
}

#[tokio::test]
async fn a_zero_group_family_reports_unavailable_without_blocking_silently() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "seeder", 1.2).await;
    insert_contribution_for(
        worker,
        &credential,
        &dataset,
        &[0],
        100,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        r#"[{"key":"clarity","step":2,"source":"reproduced"}]"#,
        None,
        None,
        BODY,
        SIM,
    )
    .await;
    insert_contribution_for(
        worker,
        &credential,
        &dataset,
        &[0],
        101,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        "[]",
        None,
        None,
        BODY,
        "provia",
    )
    .await;
    refit_once(worker, &[BodyId::new(BODY).unwrap()]).await;
    let reason: String = sqlx::query_scalar(
        "SELECT waiting_reason FROM model_calibration_schedule WHERE active = 1",
    )
    .fetch_one(worker.pool())
    .await
    .unwrap();
    assert_eq!(reason, "native_evidence");
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look IN ('classic-chrome', 'provia')",
        )
        .await,
        0
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn single_unit_seed_is_source_limited_and_published() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 400,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    set_capture_month(worker, &images[0], 3).await;
    refit(worker).await;

    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions
             WHERE look = 'classic-chrome' AND status = 'published'",
        )
        .await,
        1
    );
    let (source_limited, report): (i64, Option<String>) = sqlx::query_as(
        "SELECT source_limited, report_id FROM model_family_heads
         WHERE family = 'classic-chrome'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("family head");
    assert_eq!(source_limited, 1);
    assert!(report.is_none(), "a source-limited seed carries no report");
    let artifacts: String = sqlx::query_scalar(
        "SELECT m.artifacts FROM version_manifests m
         JOIN look_versions v ON v.id = m.look_version_id
         WHERE v.look = 'classic-chrome' AND v.version = 1",
    )
    .fetch_one(worker.pool())
    .await
    .expect("manifest");
    assert!(artifacts.contains("look.looklab"));
    assert!(artifacts.contains("preview.lut33"));
    assert!(
        artifacts.contains("card.llk"),
        "an experimental target publishes a card"
    );
    let card_bytes = std::fs::read(
        fixture
            .site
            .join("data/looks/classic-chrome/1.0.0/card.llk"),
    )
    .expect("card artifact");
    let card = read_card(&card_bytes).expect("card decodes");
    assert_eq!(card.status(), CardStatus::Experimental);
    assert!(card.grid().is_some());
    let look_bytes = std::fs::read(
        fixture
            .site
            .join("data/looks/classic-chrome/1.0.0/look.looklab"),
    )
    .expect("look artifact");
    let document = LookDocument::decode(&look_bytes).expect("look document");
    let support = document
        .uncertainty
        .support
        .as_ref()
        .expect("support scalars");
    assert!(support.values.iter().all(|value| *value == 0.0));
    let release = read_release(&fixture, 1);
    assert!(
        release
            .probes
            .iter()
            .all(|probe| !probe.support.supported() && !probe.support.evidence),
        "a single holdout unit records no held-out evidence cause"
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM model_target_eligibility_snapshots
             WHERE status = 'eligible'",
        )
        .await,
        1
    );
    let observed: Option<i64> = sqlx::query_scalar(
        "SELECT observed_groups FROM model_active_evidence_requests
         WHERE subject_key = 'shared_family:classic-chrome'
           AND request_kind = 'missing_independent_captures'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("family capture request");
    assert_eq!(observed, Some(1));
}

#[cfg(feature = "integration")]
async fn family_evidence_images(worker: &Worker) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT DISTINCT target FROM model_dependencies
         WHERE owner_kind = 'family_head' AND kind = 'image' ORDER BY target",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap()
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn reserved_renders_stay_out_of_training_and_merges_wait_for_scheduled_calibration() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let mut dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 400,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let training_credential = insert_credential(
        worker,
        CredentialId::try_from("00000000-0000-4000-8000-000000000003".to_owned()).unwrap(),
        "seeder",
        1.2,
    )
    .await;
    let (_, training) = add_contribution(worker, &training_credential, &dataset, &[0], 100).await;
    set_capture_month(worker, &training[0], 1).await;
    let mut dependencies = training.clone();
    for (index, group) in [Some([1; 16]), Some([2; 16]), None].into_iter().enumerate() {
        let source = &dataset.images[1].samples;
        let mut header = source.header().clone();
        header.rerender_group = group.map(looklab_upload::RerenderGroupId::new);
        dataset.images[1].samples = SampleSet::new(
            header,
            source.in_rgb().to_vec(),
            source.out_rgb().to_vec(),
            source.density_w().to_vec(),
            source.flags().to_vec(),
        )
        .unwrap()
        .into();
        let (_, reserved) =
            add_contribution(worker, &credential, &dataset, &[1], 101 + index as i64).await;
        set_capture_month(worker, &reserved[0], 1).await;
        dependencies.extend(reserved);
    }
    dependencies.sort_unstable();
    refit(worker).await;

    let calibration_training: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT json_extract(blob.value, '$.image')
         FROM model_calibration_versions, json_each(evidence_membership, '$.blobs') blob
         WHERE json_extract(blob.value, '$.role') = 'training'",
    )
    .fetch_all(worker.pool())
    .await
    .unwrap();
    assert_eq!(calibration_training, training);
    assert_eq!(family_evidence_images(worker).await, dependencies);

    let calibration_jobs = "SELECT COUNT(*) FROM jobs WHERE kind = 'calibration_release'";
    let before = count(worker, calibration_jobs).await;
    let mut conn = worker.pool().acquire().await.unwrap();
    for credential in [&training_credential, &credential] {
        sqlx::query("UPDATE contributions SET serial_hmac = ? WHERE credential_id = ?")
            .bind([1u8; 32].as_slice())
            .bind(credential.as_str())
            .execute(&mut *conn)
            .await
            .unwrap();
        let identity = looklab_schema::IdentityResolutionRef::new(credential.as_str()).unwrap();
        let dependency = looklab_schema::DependencyRef::required(
            looklab_schema::DependencyKind::IdentityResolution,
            looklab_schema::DependencyTarget::identity_resolution(&identity),
        );
        looklab_server::model_store::invalidate(
            &mut conn,
            &dependency,
            looklab_schema::InvalidationReason::IdentityMerge,
            102,
        )
        .await
        .unwrap();
    }
    drop(conn);
    refit(worker).await;
    assert_eq!(count(worker, calibration_jobs).await, before);
    assert_eq!(family_evidence_images(worker).await, dependencies);

    sqlx::query("UPDATE model_calibration_schedule SET next_due = 0 WHERE active = 1")
        .execute(worker.pool())
        .await
        .unwrap();
    refit(worker).await;
    assert_eq!(count(worker, calibration_jobs).await, before + 1);
    let reason: String = sqlx::query_scalar(
        "SELECT waiting_reason FROM model_calibration_schedule WHERE active = 1",
    )
    .fetch_one(worker.pool())
    .await
    .unwrap();
    assert_eq!(reason, "native_evidence");
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn two_training_units_without_reserved_captures_do_not_support() {
    const OTHER_BODY: &str = "fujifilm/x-t4";
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 4,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    std::fs::write(
        worker.config().transforms.join("fujifilm-x-t4.yaml"),
        TRANSFORM,
    )
    .expect("second body transform");
    let credential = holdout_fixture_credential(worker).await;
    let (_, mut training) =
        add_contribution(worker, &credential, &dataset, &[0, 1, 2, 3], 100).await;
    let (_, other_training) = add_contribution_for_body(
        worker,
        &credential,
        &dataset,
        &[0, 1, 2, 3],
        101,
        OTHER_BODY,
        SIM,
    )
    .await;
    training.extend(other_training);
    for image in &training {
        set_capture_month(worker, image, 3).await;
    }
    training.sort_unstable();
    worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: vec![
                    BodyId::new(BODY).expect("body"),
                    BodyId::new(OTHER_BODY).expect("body"),
                ],
            },
            0,
        )
        .await
        .expect("enqueue");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("refit");
    assert_eq!(family_evidence_images(worker).await, training);

    let look_bytes = std::fs::read(
        fixture
            .site
            .join("data/looks/classic-chrome/1.0.0/look.looklab"),
    )
    .expect("look artifact");
    let document = LookDocument::decode(&look_bytes).expect("look document");
    let mask = &document
        .uncertainty
        .support
        .as_ref()
        .expect("support scalars")
        .values;
    let release = read_release(&fixture, 1);
    let bodies: std::collections::BTreeMap<&str, u32> = release
        .provenance
        .bodies
        .iter()
        .map(|body| (body.body.as_str(), body.images))
        .collect();
    assert_eq!(bodies.get(BODY), Some(&4), "{bodies:?}");
    assert_eq!(bodies.get(OTHER_BODY), Some(&4), "{bodies:?}");
    assert_eq!(mask.len(), release.probes.len());
    let definitions = looklab_model::probes::v1();
    let mut compared = 0usize;
    for (bit, probe) in mask.iter().zip(&release.probes) {
        let xyz = definitions
            .probes
            .iter()
            .find(|definition| definition.id == probe.id)
            .map(|definition| definition.xyz)
            .expect("every release probe has a v1 definition");
        let layers = document.layers.as_ref().expect("native fits have layers");
        if looklab_export::checked_appearance(layers, xyz).is_err() {
            assert!(
                !probe.support.supported() && !probe.support.evidence,
                "infeasible probe {} recorded support",
                probe.id.as_str()
            );
            continue;
        }
        compared += 1;
        assert_eq!(
            *bit > 0.5,
            probe.support.supported(),
            "probe {}: published {bit} but the estimator recorded {:?}",
            probe.id.as_str(),
            probe.support
        );
    }
    assert!(compared > 0, "no feasible probe to compare");
    assert!(release.probes.iter().all(|probe| !probe.support.evidence));
    let cohort = release.holdout_measurements.unwrap().cohort.unwrap();
    assert_eq!(cohort.bodies.len(), 2);
    assert!(cohort.bodies.iter().all(|body| {
        body.unsupported == Some(looklab_fit::model_error::UnsupportedHoldout::NoReservedUnit)
    }));
}

#[cfg(feature = "integration")]
fn match_params(
    worker: &Worker,
    state: &looklab_schema::BodyStateRecord,
) -> looklab_schema::MatchParams {
    let bytes = std::fs::read(
        worker
            .config()
            .blobs
            .join(state.pins.body_params.sha256.to_hex()),
    )
    .expect("body params blob");
    serde_json::from_slice(&bytes).expect("body params")
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_pinned_refit_keeps_the_component_calibration_of_a_non_designated_body() {
    use looklab_schema::{
        ArtifactRole, BodyId as SchemaBodyId, BodyRealizationId, ControlEpochId, FamilyTargetId,
        LookId, ModelSubject, ModelVersionId, ProjectionUse, RealizationRevisionId, SimKey,
        TargetVersion,
    };
    use looklab_server::model_store;

    const OTHER_BODY: &str = "fujifilm/x-t4";
    const EXPOSURE_SHIFT: f64 = 0.5;
    type NoiseScales = std::collections::BTreeMap<looklab_trust::EffectiveContributorId, f64>;
    #[derive(serde::Deserialize)]
    struct FamilyFitInputs {
        log_sigma: NoiseScales,
    }
    #[derive(serde::Deserialize)]
    struct RevisionFit {
        state: RevisionFitState,
    }
    #[derive(serde::Deserialize)]
    struct RevisionFitState {
        profiled_log_sigma: NoiseScales,
    }
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let config = SynthConfig {
        seed: 21,
        images: 10,
        samples_per_image: 200,
        ..SynthConfig::default()
    };
    let dataset = looklab_fit::synth::dataset(&config);
    let mut shifted = looklab_fit::synth::dataset(&config);
    for nuisance in &mut shifted.nuisances {
        nuisance.exposure += EXPOSURE_SHIFT;
    }
    std::fs::write(
        worker.config().transforms.join("fujifilm-x-t4.yaml"),
        TRANSFORM,
    )
    .expect("second body transform");
    let credential = holdout_fixture_credential(worker).await;
    let (_, designated) = add_contribution(worker, &credential, &dataset, &[0, 1, 2], 100).await;
    let (_, other_images) =
        add_contribution_for_body(worker, &credential, &shifted, &[3, 4], 101, OTHER_BODY, SIM)
            .await;
    for image in designated.iter().chain(&other_images) {
        set_capture_month(worker, image, 3).await;
    }
    let other = SchemaBodyId::new(OTHER_BODY).expect("body");
    let realization = BodyRealizationId {
        body: other.clone(),
        epoch: ControlEpochId::new(1),
        native_sim: SimKey::new("provia").expect("sim"),
    };
    let subject = ModelSubject::BodyRealization { realization }.key();
    let (_, provia) = add_contribution_for_body(
        worker,
        &credential,
        &dataset,
        &[5, 6, 7],
        102,
        BODY,
        "provia",
    )
    .await;
    for image in &provia {
        set_capture_month(worker, image, 4).await;
    }
    let bodies = vec![
        BodyId::new(BODY).expect("body"),
        BodyId::new(OTHER_BODY).expect("body"),
    ];
    refit_once(worker, &bodies).await;
    assert_eq!(
        family_head_version(worker, LOOK).await,
        Some(1),
        "the component refit is the family's first publication"
    );
    assert_eq!(family_head_version(worker, "provia").await, Some(1));
    const MEMBER_REVISIONS: &str = "SELECT COUNT(*) FROM model_realization_revisions
        WHERE body = 'fujifilm/x-t4' AND family = 'classic-chrome'";
    let initial_revisions = count(worker, MEMBER_REVISIONS).await;
    assert_no_successor_refit(worker).await;
    let component_states = model_store::body_states(
        &mut worker.pool().acquire().await.expect("connection"),
        Some(&other),
    )
    .await
    .expect("component body states");
    let target = FamilyTargetId {
        family: LookId::new("provia").expect("family"),
        version: TargetVersion::new(1).expect("target version"),
    };
    let fit_pin = model_store::pinned_fit_inputs(
        &mut worker.pool().acquire().await.expect("connection"),
        &target,
    )
    .await
    .expect("family fit inputs")
    .expect("component published its numerical inputs");
    let member_id = looklab_server::admin::trust_id(&credential)
        .expect("member credential")
        .into();
    let experimental = insert_credential(
        worker,
        CredentialId::try_from("00000000-0000-4000-8000-000000000003".to_owned()).unwrap(),
        "seeder",
        1.2,
    )
    .await;
    let experimental_id = looklab_server::admin::trust_id(&experimental)
        .expect("experimental credential")
        .into();
    let read = |hash: looklab_schema::Sha256Hex| {
        std::fs::read(worker.config().blobs.join(hash.to_hex())).expect("private artifact")
    };
    let family_fit: FamilyFitInputs =
        serde_json::from_slice(&read(fit_pin)).expect("qualified noise");
    assert!(family_fit.log_sigma.contains_key(&member_id));
    assert!(!family_fit.log_sigma.contains_key(&experimental_id));
    let (_, other_provia) = add_contribution_for_body(
        worker,
        &experimental,
        &shifted,
        &[8, 9],
        103,
        OTHER_BODY,
        "provia",
    )
    .await;
    for image in &other_provia {
        set_capture_month(worker, image, 3).await;
    }
    model_store::note_fit_evidence(
        &mut worker.pool().acquire().await.unwrap(),
        &BodyRealizationId {
            body: other.clone(),
            epoch: ControlEpochId::new(1),
            native_sim: SimKey::new("provia").unwrap(),
        },
        Some(&target.family),
        looklab_worker::clock::now_unix(),
    )
    .await
    .unwrap();
    refit_once(worker, &bodies).await;
    assert_no_successor_refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    assert_eq!(family_head_version(worker, "provia").await, Some(1));
    assert_eq!(count(worker, MEMBER_REVISIONS).await, initial_revisions);
    let mut conn = worker.pool().acquire().await.expect("connection");
    assert_eq!(
        model_store::pinned_fit_inputs(&mut conn, &target)
            .await
            .expect("family fit inputs"),
        Some(fit_pin),
        "a conditional fit cannot replace the family fit inputs",
    );
    let revisions = model_store::realization_revisions(&mut conn, Some(&subject))
        .await
        .expect("revisions");
    let projections =
        model_store::current_projections(&mut conn, &subject, ProjectionUse::ExperimentalMatch)
            .await
            .expect("projections");
    let selected: Vec<&model_store::StoredRealizationRevision> = projections
        .iter()
        .filter_map(|projection| match &projection.selected_candidate {
            Some(ModelVersionId::BodyRealization { realization }) => {
                let id = RealizationRevisionId::for_version(realization);
                revisions.iter().find(|revision| revision.id == id)
            }
            _ => None,
        })
        .collect();
    assert!(
        !selected.is_empty(),
        "experimental matching selects a realization of {OTHER_BODY}: {projections:?}"
    );
    let states = model_store::body_states(&mut conn, Some(&other))
        .await
        .expect("body states");
    for revision in selected {
        let artifacts =
            model_store::artifacts(&mut conn, "realization_revision", revision.id.as_str())
                .await
                .expect("revision artifacts");
        let provenance = artifacts
            .iter()
            .find(|artifact| artifact.role == ArtifactRole::FitResume)
            .expect("revision records its fit provenance");
        let provenance: RevisionFit =
            serde_json::from_slice(&read(provenance.sha256)).expect("realization noise");
        let noise = &provenance.state.profiled_log_sigma;
        assert!(!noise.contains_key(&member_id));
        let fitted = noise[&experimental_id];
        assert!(
            fitted.is_finite() && (fitted - libm::log(1.5)).abs() > 0.05,
            "nonmember contributor noise was not profiled: {fitted}"
        );
        let pinned = states
            .iter()
            .find(|state| state.version == revision.body_state_version)
            .expect("selected body state");
        let component = component_states
            .iter()
            .find(|state| state.stage == pinned.stage)
            .expect("component body state");
        assert_eq!(
            pinned.version, component.version,
            "the nonmember pins the component calibration"
        );
        let pinned_params = match_params(worker, pinned);
        let component_params = match_params(worker, component);
        assert!(
            component_params
                .exposure
                .iter()
                .any(|mode| mode.offset.abs() > EXPOSURE_SHIFT / 5.0),
            "the component calibrates {OTHER_BODY} against the designated body: {component_params:?}"
        );
        assert_eq!(
            pinned_params.exposure.len(),
            component_params.exposure.len()
        );
        for (pinned, component) in pinned_params
            .exposure
            .iter()
            .zip(&component_params.exposure)
        {
            assert_eq!(pinned.mode, component.mode);
            assert!(
                (pinned.offset - component.offset).abs() < 1e-9,
                "exposure offset of mode {:?}: pinned {} but the component published {}",
                pinned.mode,
                pinned.offset,
                component.offset
            );
        }
        for (index, (pinned, component)) in pinned_params
            .transform
            .delta
            .iter()
            .zip(&component_params.transform.delta)
            .enumerate()
        {
            assert!(
                (pinned - component).abs() < 1e-9,
                "delta[{index}]: pinned {pinned} but the component published {component}"
            );
        }
        assert_eq!(pinned_params.wb, component_params.wb);
    }
}

#[tokio::test]
#[ignore = "release-mode timing check for 1000 images"]
#[cfg(feature = "full-scale")]
async fn refit_1000_images_under_target() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1000,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "seeder", 1.2).await;
    let indices: Vec<usize> = (0..1000).collect();
    add_contribution(worker, &credential, &dataset, &indices, 100).await;

    worker
        .enqueue(
            &JobPayload::NightlyRefit {
                bodies: vec![looklab_upload::BodyId::new(BODY).expect("body")],
            },
            0,
        )
        .await
        .expect("enqueue");
    let started = std::time::Instant::now();
    worker.run_once().await.expect("refit").expect("job");
    let elapsed = started.elapsed();
    println!("1000-image Look refit: {elapsed:?}");
    assert!(elapsed.as_secs() < 900, "{elapsed:?}");
    assert_eq!(
    count(
        worker,
        "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome' AND status = 'published'",
    )
    .await,
    1,
    "one 1k batch published no version in {elapsed:?}",
);
    let release = read_release(&fixture, 1);
    assert!(
        release.converged,
        "the 1k batch did not converge in {elapsed:?}",
    );
}

const REFERENCE_SETTINGS: &str = r#"[{"key":"color","step":0,"source":"reproduced"},
    {"key":"color_chrome_effect","step":0,"source":"reproduced"},
    {"key":"color_chrome_fx_blue","step":0,"source":"reproduced"},
    {"key":"dynamic_range","step":0,"source":"reproduced"},
    {"key":"highlight_tone","step":0,"source":"reproduced"},
    {"key":"shadow_tone","step":0,"source":"reproduced"},
    {"key":"wb_shift_b","step":0,"source":"reproduced"},
    {"key":"wb_shift_r","step":0,"source":"reproduced"}]"#;

/// A recipe that states one look-affecting control away from its default.
#[cfg(feature = "integration")]
const RECIPE_SETTINGS: &str = r#"[{"key":"color","step":2,"source":"reproduced"}]"#;

/// Native evidence at the recipe's control value, every other look-affecting control
/// at its default.
#[cfg(feature = "integration")]
const RECIPE_EVIDENCE_SETTINGS: &str = r#"[{"key":"color","step":2,"source":"reproduced"},
    {"key":"color_chrome_effect","step":0,"source":"reproduced"},
    {"key":"color_chrome_fx_blue","step":0,"source":"reproduced"},
    {"key":"dynamic_range","step":0,"source":"reproduced"},
    {"key":"highlight_tone","step":0,"source":"reproduced"},
    {"key":"shadow_tone","step":0,"source":"reproduced"},
    {"key":"wb_shift_b","step":0,"source":"reproduced"},
    {"key":"wb_shift_r","step":0,"source":"reproduced"}]"#;

const NONDEFAULT_SETTINGS: &str = r#"[{"key":"color","step":0,"source":"reproduced"},
    {"key":"color_chrome_effect","step":0,"source":"reproduced"},
    {"key":"color_chrome_fx_blue","step":0,"source":"reproduced"},
    {"key":"dynamic_range","step":1,"source":"reproduced"},
    {"key":"highlight_tone","step":0,"source":"reproduced"},
    {"key":"shadow_tone","step":0,"source":"reproduced"},
    {"key":"wb_shift_b","step":0,"source":"reproduced"},
    {"key":"wb_shift_r","step":0,"source":"reproduced"}]"#;

async fn install_two_epoch_snapshot(worker: &Worker) {
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let root = worker.config().snapshot_dir.join("v1");
    copy_body_files(&shipped, &root);
    let path = root.join("bodies/fujifilm-x-t5.yaml");
    let schema = std::fs::read_to_string(&path).expect("schema");
    let start = schema.find("  - id: 1").expect("epoch one");
    let second = schema[start..].replace("  - id: 1", "  - id: 2").replace(
        "firmware: { from: \"1.00\", to: \"1.99\" }",
        "firmware: { from: \"2.00\", to: \"2.99\" }",
    );
    std::fs::write(&path, format!("{schema}{second}")).expect("two-epoch schema");
    let hash = write_snapshot_manifest(&root, 1);
    sqlx::query(
        "INSERT INTO community_snapshot_activation
         (id, version, content_hash, activated_at)
         VALUES (1, 1, ?, 0)",
    )
    .bind(hash)
    .execute(worker.pool())
    .await
    .expect("activation");
}

#[tokio::test]
async fn experimental_settings_cannot_change_qualified_weights() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let qualified = add_credential(worker, "seeder", 1.2).await;
    add_contribution_with(
        worker,
        &qualified,
        &dataset,
        &[0],
        100,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        REFERENCE_SETTINGS,
    )
    .await;
    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(LOOK).expect("look");
    let mut combination = looklab_schema::SettingCombination::new();
    combination.insert(
        looklab_schema::ControlKey::new("dynamic_range").expect("control"),
        looklab_schema::SettingValue::Enum(looklab_schema::EnumValue::new("dr100").expect("value")),
    );
    for name in [
        "highlight_tone",
        "shadow_tone",
        "color",
        "wb_shift_r",
        "wb_shift_b",
    ] {
        combination.insert(
            looklab_schema::ControlKey::new(name).expect("control"),
            looklab_schema::SettingValue::Step(0),
        );
    }
    for name in ["color_chrome_effect", "color_chrome_fx_blue"] {
        combination.insert(
            looklab_schema::ControlKey::new(name).expect("control"),
            looklab_schema::SettingValue::Enum(
                looklab_schema::EnumValue::new("off").expect("value"),
            ),
        );
    }
    let mut mask = looklab_schema::SupportedMask::new();
    for index in 0..288 {
        mask.insert(looklab_schema::CellId::new(format!("cell-{index}")).expect("cell"));
    }
    let scope = looklab_worker::pool::EvidenceScope::Qualified {
        report: looklab_schema::ReportScope {
            points: vec![looklab_schema::AssessedPoint {
                settings: combination,
                firmware: None,
                wb_mode: None,
            }],
            combination_basis: looklab_schema::CombinationBasis::Enumerated,
            defaults_assessed: false,
            output_encoding: looklab_schema::OutputEncoding::Srgb,
            colour_cells: Vec::new(),
            exposure_cells: Vec::new(),
            assessed_bodies: vec![body.clone()],
            assessed_domain: looklab_schema::DomainId::new("supported-probes").expect("domain"),
        },
        mask,
        pinned: looklab_worker::assessment::PinnedModes {
            firmware: vec![looklab_schema::FirmwareId {
                body: body.clone(),
                epoch: looklab_schema::ControlEpochId::new(1),
                version: "1.50".parse().expect("firmware"),
            }],
            wb_modes: vec![looklab_schema::WbModeKey::new("Daylight").expect("wb")],
        },
    };
    let pools =
        looklab_worker::pool::build_all(worker.pool(), worker.config(), &body, &look, &scope)
            .await
            .expect("pools");
    let before = looklab_worker::weights::weigh_family(
        &pools,
        &looklab_trust::TrustParams::default(),
        &looklab_worker::weights::RootWeights::default(),
        &looklab_worker::weights::ConsistencyScores::default(),
    )
    .expect("weights");
    let before_weights: std::collections::BTreeMap<_, _> = before
        .images
        .iter()
        .map(|entry| (entry.image, entry.effective_look_weight()))
        .collect();
    assert_eq!(before_weights.len(), 1);

    let experimental = add_credential(worker, "new", 0.5).await;
    let (contribution, _) = add_contribution_with(
        worker,
        &experimental,
        &dataset,
        &[1],
        200,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        NONDEFAULT_SETTINGS,
    )
    .await;

    let pools =
        looklab_worker::pool::build_all(worker.pool(), worker.config(), &body, &look, &scope)
            .await
            .expect("pools");
    let after = looklab_worker::weights::weigh_family(
        &pools,
        &looklab_trust::TrustParams::default(),
        &looklab_worker::weights::RootWeights::default(),
        &looklab_worker::weights::ConsistencyScores::default(),
    )
    .expect("weights");
    for (image, weight) in &before_weights {
        let entry = after.get(image).expect("qualified image remains weighted");
        assert_eq!(entry.effective_look_weight(), *weight);
    }
    let out_of_scope: Vec<_> = pools
        .iter()
        .flat_map(|pool| pool.images.iter())
        .filter(|image| image.contribution.id == contribution)
        .collect();
    assert_eq!(out_of_scope.len(), 1);
    assert_eq!(
        out_of_scope[0].eligibility,
        looklab_worker::pool::EvidenceEligibility::Ineligible(vec![
            looklab_worker::pool::EvidenceBlocker::OutOfScope
        ])
    );

    let experimental_pools = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("experimental pools");
    let experimental_image = experimental_pools
        .iter()
        .flat_map(|pool| pool.images.iter())
        .find(|image| image.contribution.id == contribution)
        .expect("experimental image");
    assert!(
        experimental_image.is_eligible(),
        "the excluded observation must remain available to experimental realizations"
    );
}

#[cfg(feature = "integration")]
async fn family_head_version(worker: &Worker, look: &str) -> Option<i64> {
    sqlx::query_scalar("SELECT head_version FROM model_family_heads WHERE family = ?")
        .bind(look)
        .fetch_optional(worker.pool())
        .await
        .expect("family head")
}

#[cfg(feature = "integration")]
async fn effective_look_weights(
    worker: &Worker,
    look: &str,
) -> std::collections::BTreeMap<String, f64> {
    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(look).expect("look");
    let report = looklab_worker::weights::inspect(worker.pool(), worker.config(), &body, &look)
        .await
        .expect("weights");
    report
        .images
        .iter()
        .map(|image| (image.image.as_str().to_owned(), image.effective_look_weight))
        .collect()
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn experimental_only_evidence_leaves_a_component_target_unchanged() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 14,
        samples_per_image: 300,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let ids = fixture_image_ids(14);
    let (_, chrome) = add_contribution(
        worker,
        &credential,
        &dataset,
        &[0, 1, 2, 3, 4, 5, 6, 7],
        100,
    )
    .await;
    set_capture_months(worker, &chrome, 3).await;
    assign_image_ids(worker, &chrome, &ids[..8]).await;
    let (_, provia) = add_contribution_for_body(
        worker,
        &credential,
        &dataset,
        &[9, 10, 11, 12],
        100,
        BODY,
        "provia",
    )
    .await;
    set_capture_months(worker, &provia, 4).await;
    assign_image_ids(worker, &provia, &ids[8..12]).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    assert_eq!(family_head_version(worker, "provia").await, Some(1));

    note_native_fixture_arrival(worker).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    assert_eq!(family_head_version(worker, "provia").await, Some(1));
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        1
    );

    let calibrations = count(worker, "SELECT COUNT(*) FROM model_calibration_versions").await;
    let (_, late) = add_contribution(worker, &credential, &dataset, &[8], 200).await;
    set_capture_months(worker, &late, 5).await;
    assign_image_ids(worker, &late, &ids[12..13]).await;
    note_native_fixture_arrival(worker).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        2
    );
    const REVISION_COUNT: &str = "SELECT COUNT(*) FROM model_realization_revisions";
    const DIAGNOSTIC_COUNT: &str =
        "SELECT COUNT(*) FROM model_realization_revisions WHERE status = 'diagnostic'";
    let revisions = count(worker, REVISION_COUNT).await;
    let diagnostics = count(worker, DIAGNOSTIC_COUNT).await;
    assert_eq!(
        diagnostics, 3,
        "each family records one diagnostic at each published pin"
    );
    let reputation: f64 = sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
        .bind(credential.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("reputation");
    let applied = count(
        worker,
        "SELECT COUNT(*) FROM release_reputation_applied WHERE look = 'classic-chrome'",
    )
    .await;
    let weights = effective_look_weights(worker, LOOK).await;

    // Grain is spatial and only "off" is tolerated, so this observation enters no fit.
    let experimental = add_credential(worker, "new", 0.5).await;
    let (_, excluded) = add_contribution_with(
        worker,
        &experimental,
        &dataset,
        &[13],
        300,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        r#"[{"key":"grain","step":1,"source":"reproduced"}]"#,
    )
    .await;
    assign_image_ids(worker, &excluded, &ids[13..]).await;
    note_native_fixture_arrival(worker).await;
    refit_once(worker, &[BodyId::new(BODY).expect("body")]).await;
    assert_no_successor_refit(worker).await;
    assert_eq!(count(worker, REVISION_COUNT).await, revisions);
    assert_eq!(count(worker, DIAGNOSTIC_COUNT).await, diagnostics);

    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    assert_eq!(family_head_version(worker, "provia").await, Some(1));
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM model_calibration_versions").await,
        calibrations
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM look_versions WHERE look = 'classic-chrome'",
        )
        .await,
        2
    );
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM release_reputation_applied WHERE look = 'classic-chrome'",
        )
        .await,
        applied
    );
    let unchanged: f64 = sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
        .bind(credential.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("reputation");
    assert!((unchanged - reputation).abs() < 1e-9);
    let experimental_reputation: f64 =
        sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
            .bind(experimental.as_str())
            .fetch_one(worker.pool())
            .await
            .expect("experimental reputation");
    assert_eq!(experimental_reputation, 0.5);
    assert_eq!(effective_look_weights(worker, LOOK).await, weights);
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_head_advance_fits_only_the_nonmember_against_the_new_pin() {
    use looklab_schema::{BodyRealizationId, ControlEpochId, ModelSubject, SimKey};
    use looklab_server::model_store::{self, RealizationEstimator};

    const OTHER_BODY: &str = "fujifilm/x-t4";
    let fixture = fixture().await;
    let worker = &fixture.worker;
    std::fs::write(
        worker.config().transforms.join("fujifilm-x-t4.yaml"),
        TRANSFORM,
    )
    .expect("second body transform");
    let other = BodyRealizationId {
        body: BodyId::new(OTHER_BODY).expect("body"),
        epoch: ControlEpochId::new(1),
        native_sim: SimKey::new(SIM).expect("sim"),
    };
    let other_subject = ModelSubject::BodyRealization { realization: other }.key();
    let member_subject = realization_subject();
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    set_capture_month(worker, &images[0], 3).await;
    let bodies = [
        BodyId::new(BODY).expect("body"),
        BodyId::new(OTHER_BODY).expect("body"),
    ];
    refit_once(worker, &bodies).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    assert_no_successor_refit(worker).await;

    let (_, images) =
        add_contribution_for_body(worker, &credential, &dataset, &[1], 200, OTHER_BODY, SIM).await;
    set_capture_month(worker, &images[0], 3).await;
    sqlx::query(
        "INSERT INTO look_refit_requests (look, generation, reverted_version, requested_at)
         VALUES (?, 1, 1, 0)",
    )
    .bind(LOOK)
    .execute(worker.pool())
    .await
    .expect("moderator refit request");
    let job = worker
        .enqueue(&JobPayload::RevertRefit, 0)
        .await
        .expect("refit job");
    assert_eq!(worker.run_once().await.expect("refit"), Some(job));
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .unwrap();
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));

    let mut conn = worker.pool().acquire().await.expect("connection");
    let members = model_store::realization_revisions(&mut conn, Some(&member_subject))
        .await
        .expect("member revisions");
    let dependents = model_store::realization_revisions(&mut conn, Some(&other_subject))
        .await
        .expect("dependent revisions");
    let signatures = |revisions: &[model_store::StoredRealizationRevision]| {
        revisions
            .iter()
            .map(|revision| (revision.target.version.get(), revision.estimator))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        signatures(&members),
        vec![
            (1, RealizationEstimator::FamilyUpdate),
            (1, RealizationEstimator::Diagnostic),
            (2, RealizationEstimator::FamilyUpdate),
            (2, RealizationEstimator::Diagnostic),
        ]
    );
    assert_eq!(
        signatures(&dependents)
            .into_iter()
            .filter(|(target, _)| *target == 2)
            .collect::<Vec<_>>(),
        vec![
            (2, RealizationEstimator::Conditional),
            (2, RealizationEstimator::Diagnostic),
        ],
    );
    drop(conn);
    assert_no_successor_refit(worker).await;
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_newer_conditional_member_revision_does_not_replace_the_joint_card_or_projection() {
    use looklab_schema::{
        BodyRealizationVersionId, ModelVersionId, ProjectionUse, QualificationCapability,
        RealizationRevisionId, ScopeKey, SubjectKey,
    };
    use looklab_server::model_store::{
        self, ExpectedSelection, JobLease, NewRealizationRevision, RealizationEstimator,
        RealizationSelection, RealizationStage, SelectionOutcome, SelectionRef, SelectionRejection,
    };

    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 1,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) = add_contribution(worker, &credential, &dataset, &[0], 100).await;
    set_capture_month(worker, &images[0], 3).await;
    refit_once(worker, &[BodyId::new(BODY).expect("body")]).await;

    let subject = realization_subject();
    let scope = ScopeKey::all();
    let capability = QualificationCapability::NativePrediction;
    let mut conn = worker.pool().acquire().await.expect("connection");
    let before = model_store::current_projection(
        &mut conn,
        &subject,
        ProjectionUse::ExperimentalMatch,
        capability,
        &scope,
    )
    .await
    .expect("projection")
    .expect("selected projection");
    let Some(ModelVersionId::BodyRealization {
        realization: joint_pin,
    }) = &before.selected_candidate
    else {
        panic!("native joint selection is absent");
    };
    let joint_id = RealizationRevisionId::for_version(joint_pin);
    let joint = model_store::realization_revision(&mut conn, &joint_id)
        .await
        .expect("joint revision")
        .expect("joint revision stored");
    let joint_card = model_store::realization_revisions(&mut conn, Some(&subject))
        .await
        .expect("revisions")
        .into_iter()
        .filter(|revision| revision.estimator == RealizationEstimator::FamilyUpdate)
        .max_by_key(|revision| revision.version)
        .expect("joint card")
        .id;
    let now = looklab_worker::clock::now_unix();
    let (_, version) =
        model_store::reserve_realization_version(&mut conn, &joint.subject, &joint.target, now)
            .await
            .expect("conditional reservation");
    let conditional = NewRealizationRevision {
        subject: &joint.subject,
        version,
        stage: RealizationStage::Native,
        estimator: RealizationEstimator::Conditional,
        target: &joint.target,
        body_state_version: joint.body_state_version,
        input_transform_version: joint.input_transform_version,
        realization_params_version: joint.realization_params_version,
        control_response_version: joint.control_response_version,
        clip_k: joint.clip_k,
        fit_sample_counts: joint.fit_sample_counts,
        status: joint.status,
        status_reason: None,
        safety: joint.safety,
        artifacts: &joint.artifacts,
        dependencies: &joint.dependencies,
    };
    model_store::insert_realization_revision(&mut conn, &conditional, now)
        .await
        .expect("newer safe conditional");
    let conditional_id = RealizationRevisionId::for_version(&BodyRealizationVersionId {
        realization: joint.subject.clone(),
        version,
        target: joint.target.clone(),
    });
    let job = looklab_server::JobId::new();
    sqlx::query(
        "INSERT INTO jobs (id, kind, payload, status, attempts, run_after, created_at)
         VALUES (?, 'refit', '{}', 'running', 1, 0, 0)",
    )
    .bind(job.as_str())
    .execute(&mut *conn)
    .await
    .expect("selection job");
    let snapshot = model_store::dependency_snapshot(&mut conn, &joint.dependencies)
        .await
        .expect("snapshot");
    let anchor =
        model_store::subject_state(&mut conn, &SubjectKey::for_family(&joint.target.family))
            .await
            .expect("family state")
            .and_then(|state| state.anchor_revision);
    let selection = model_store::select_realization(
        &mut conn,
        &RealizationSelection {
            subject: &subject,
            sources: &looklab_worker::source_identity::sources().storage(),
            use_: ProjectionUse::ExperimentalMatch,
            capability,
            scope_key: &scope,
            revision: &conditional_id,
            target: &joint.target,
            report: None,
            supersedes: &[],
            expected: ExpectedSelection::Selected(SelectionRef {
                revision: &joint_id,
                report: None,
            }),
            expected_anchor: anchor,
            lease: JobLease {
                job: &job,
                attempts: 1,
            },
            snapshot: &snapshot,
            observed_pending: before.pending_generation,
        },
        now,
    )
    .await
    .expect("selection attempt");
    assert_eq!(
        selection,
        SelectionOutcome::Rejected(SelectionRejection::SupersededEstimator)
    );
    let after = model_store::current_projection(
        &mut conn,
        &subject,
        ProjectionUse::ExperimentalMatch,
        capability,
        &scope,
    )
    .await
    .expect("projection")
    .expect("selected projection");
    assert!(after.applicability.is_current());
    assert_eq!(after.selected_candidate, before.selected_candidate);
    sqlx::query(
        "UPDATE model_current_projections
         SET selected_candidate_id = ?, selected_candidate_version = ?
         WHERE subject_key = ? AND \"use\" = ? AND capability = ? AND scope_key = ?",
    )
    .bind(conditional_id.as_str())
    .bind(i64::from(version.get()))
    .bind(subject.as_str())
    .bind(ProjectionUse::ExperimentalMatch.as_str())
    .bind(capability.as_str())
    .bind(scope.as_str())
    .execute(&mut *conn)
    .await
    .expect("legacy projection fixture");
    drop(conn);

    let config = looklab_worker::publish::PublishConfig::from_worker(worker.config());
    looklab_worker::publish::publish_with_pool(worker.pool(), &config)
        .await
        .expect("publish body card");
    let bytes =
        std::fs::read(fixture.site.join(format!("data/bodies/{BODY}.json"))).expect("body page");
    let page: looklab_publish::BodyPage = serde_json::from_slice(&bytes).expect("body page JSON");
    let card = page
        .native_looks
        .iter()
        .find(|card| card.epoch == 1 && card.sim_key.as_str() == SIM)
        .and_then(|card| card.realization.as_ref())
        .expect("experimental card");
    assert_eq!(card.revision, joint_card);

    refit_once(worker, &[BodyId::new(BODY).expect("body")]).await;
    let mut conn = worker.pool().acquire().await.expect("connection");
    let repaired = model_store::current_projection(
        &mut conn,
        &subject,
        ProjectionUse::ExperimentalMatch,
        capability,
        &scope,
    )
    .await
    .expect("projection")
    .expect("repaired projection");
    assert!(repaired.applicability.is_current());
    assert_eq!(repaired.selected_candidate, before.selected_candidate);
}

#[cfg(feature = "integration")]
fn qualified_report_provenance() -> looklab_schema::ReportProvenance {
    use looklab_schema::{ProbeSetId, RuleRevision, Sha256Hex};
    let sources = looklab_worker::source_identity::sources();
    looklab_schema::ReportProvenance {
        rule_revision: RuleRevision::new("rule/1").expect("rule"),
        fitter: sources.fitter.clone(),
        evaluator: sources.evaluator.clone(),
        model: sources.model.clone(),
        probe_set: ProbeSetId::new("v1").expect("probes"),
        effective_options: Sha256Hex::from_bytes([0; 32]),
        partition_policy: Sha256Hex::from_bytes([1; 32]),
        assessment_seeds: vec![1],
    }
}

#[cfg(feature = "integration")]
fn qualified_report_metrics(
    capability: looklab_schema::QualificationCapability,
) -> looklab_schema::ReportMetrics {
    use looklab_schema::{MetricKey, QualificationCapability, ReportMetrics};
    let mut metrics = ReportMetrics::new();
    metrics.insert(MetricKey::SupportedCells, 288.0);
    metrics.insert(MetricKey::AssessedCells, 288.0);
    metrics.insert(MetricKey::Coverage, 0.9);
    match capability {
        QualificationCapability::NativePrediction => {
            metrics.insert(MetricKey::MedianDe, 1.0);
        }
        QualificationCapability::ControlsMatching => {
            metrics.insert(MetricKey::MedianDePostClip, 1.0);
        }
        QualificationCapability::CrossBodyAdmission => {
            metrics.insert(MetricKey::CrossBodyMedianDisagreementDe, 1.0);
        }
    }
    metrics
}

/// Admits the fitted realization for the firmware the report point names.
#[cfg(feature = "integration")]
async fn admit_qualified_realization(
    worker: &Worker,
    credential: &CredentialId,
    images: &[String],
) {
    use looklab_schema::{
        ArtifactRole, AssessedPoint, AssessmentOutcome, BodyId as SchemaBodyId, BodyRealizationId,
        BodyRealizationVersionId, CellId, CohortAdmissionRequest, CohortMember, CombinationBasis,
        ControlEpochId, DependencyKind, DependencyRef, DependencyTarget, DomainId,
        EnginePrerequisite, FamilyTargetId, FirmwareId, LookId, MetricKey, ModelReport,
        ModelSubject, ModelVersionId, OutputEncoding, PendingGeneration, ProjectionUse,
        QualificationCapability, RealizationRevisionId, RealizationStatus, ReportMetrics,
        ReportScope, RuleRevision, SettingCombination, SimKey, SourceRef, SubjectKey,
        SupportedMask, TargetVersion,
    };
    use looklab_server::JobId;
    use looklab_server::model_store::{
        self, DiagnosticVerdict, DiagnosticWeightComponents, EvidenceMembership, ExpectedSelection,
        JobLease, QualifiedImageOutcome, QualifiedImageStats, QualifiedImageWrite,
        RealizationSelection, SelectionOutcome,
    };

    let holdout_credential = insert_credential(
        worker,
        CredentialId::try_from("00000000-0000-4000-8000-000000000003".to_owned()).unwrap(),
        "seeder",
        1.2,
    )
    .await;
    let holdout = looklab_fit::synth::dataset(&SynthConfig {
        seed: 10_489,
        images: 1,
        samples_per_image: 100,
        ..SynthConfig::default()
    });
    let (_, holdout) =
        add_reference_contribution(worker, &holdout_credential, &holdout, &[0], 999).await;
    set_capture_month(worker, &holdout[0], 8).await;
    let membership = EvidenceMembership {
        evaluated_images: vec![looklab_schema::ImageRef::new(&holdout[0]).unwrap()],
        ..EvidenceMembership::default()
    };

    let family = LookId::new(LOOK).expect("family");
    let schema_body = SchemaBodyId::new(BODY).expect("body");
    let realization = BodyRealizationId {
        body: schema_body.clone(),
        epoch: ControlEpochId::new(1),
        native_sim: SimKey::new(SIM).expect("sim"),
    };
    let target = FamilyTargetId {
        family: family.clone(),
        version: TargetVersion::new(1).expect("target"),
    };
    let firmware = FirmwareId {
        body: schema_body.clone(),
        epoch: ControlEpochId::new(1),
        version: "1.50".parse().expect("firmware"),
    };
    let domain = DomainId::new("qualified-control").expect("domain");
    let mut cells = Vec::new();
    let mut mask = SupportedMask::new();
    for index in 0..288 {
        let cell = CellId::new(format!("cell-{index}")).expect("cell");
        mask.insert(cell.clone());
        cells.push(cell);
    }
    let scope = ReportScope {
        points: vec![AssessedPoint {
            settings: SettingCombination::new(),
            firmware: Some(firmware),
            wb_mode: None,
        }],
        combination_basis: CombinationBasis::Enumerated,
        defaults_assessed: true,
        output_encoding: OutputEncoding::Srgb,
        colour_cells: cells,
        exposure_cells: Vec::new(),
        assessed_bodies: vec![schema_body.clone()],
        assessed_domain: domain.clone(),
    };
    let other_body = SchemaBodyId::new("sony/a7").expect("other body");
    let mut admission_scope = scope.clone();
    admission_scope.points.push(AssessedPoint {
        settings: SettingCombination::new(),
        firmware: Some(FirmwareId {
            body: other_body.clone(),
            epoch: ControlEpochId::new(1),
            version: "1.00".parse().expect("other firmware"),
        }),
        wb_mode: None,
    });
    admission_scope.assessed_bodies = vec![schema_body.clone(), other_body];
    let subject = ModelSubject::BodyRealization {
        realization: realization.clone(),
    }
    .key();
    let mut conn = worker.pool().acquire().await.expect("connection");
    let stored = model_store::realization_revisions(&mut conn, Some(&subject))
        .await
        .expect("revisions")
        .into_iter()
        .filter(|revision| {
            revision.target == target
                && revision.status == RealizationStatus::Candidate
                && revision
                    .artifacts
                    .iter()
                    .any(|artifact| artifact.role == ArtifactRole::RealizationParams)
        })
        .min_by_key(|revision| revision.version)
        .expect("a candidate revision with realization parameters");
    let version = BodyRealizationVersionId {
        realization: realization.clone(),
        version: stored.version,
        target: target.clone(),
    };
    let revision = RealizationRevisionId::for_version(&version);
    let candidate = ModelVersionId::BodyRealization {
        realization: version.clone(),
    };
    let member_report = model_store::insert_report(
        &mut conn,
        &ModelReport {
            subject: ModelSubject::BodyRealization {
                realization: realization.clone(),
            },
            candidate: candidate.clone(),
            capability: QualificationCapability::NativePrediction,
            scope: scope.clone(),
            provenance: qualified_report_provenance(),
            outcome: AssessmentOutcome::Pass,
            metrics: qualified_report_metrics(QualificationCapability::NativePrediction),
            native_discrepancy: Default::default(),
            supported_mask: mask.clone(),
            limitations: Vec::new(),
            evidence_requests: Vec::new(),
        },
        &[],
        &[],
        &membership,
        0,
    )
    .await
    .expect("member report");
    let mut engine_metrics = ReportMetrics::new();
    engine_metrics.insert(MetricKey::RecoveryRate, 0.9);
    engine_metrics.insert(MetricKey::Coverage, 0.9);
    engine_metrics.insert(MetricKey::AssessedCells, 288.0);
    engine_metrics.insert(MetricKey::SupportedCells, 288.0);
    let engine = model_store::insert_engine_prerequisite(
        &mut conn,
        &EnginePrerequisite {
            engine: SourceRef::new("engine@1").expect("engine"),
            rule_revision: RuleRevision::new("p4.3/1").expect("rule"),
            outcome: AssessmentOutcome::Pass,
            metrics: engine_metrics,
            supported_mask: mask.clone(),
            limitations: Vec::new(),
        },
        0,
    )
    .await
    .expect("engine prerequisite");
    let engine_dependency = DependencyRef::required(
        DependencyKind::EngineQualification,
        DependencyTarget::engine_qualification(&engine),
    );
    let admission = model_store::insert_report(
        &mut conn,
        &ModelReport {
            subject: ModelSubject::SharedFamily {
                family: family.clone(),
            },
            candidate: ModelVersionId::SharedFamily {
                target: target.clone(),
            },
            capability: QualificationCapability::CrossBodyAdmission,
            scope: admission_scope,
            provenance: qualified_report_provenance(),
            outcome: AssessmentOutcome::Pass,
            metrics: qualified_report_metrics(QualificationCapability::CrossBodyAdmission),
            native_discrepancy: Default::default(),
            supported_mask: mask.clone(),
            limitations: Vec::new(),
            evidence_requests: Vec::new(),
        },
        &[engine_dependency],
        &[],
        &EvidenceMembership::default(),
        0,
    )
    .await
    .expect("admission report");
    model_store::record_cohort_admission(
        &mut conn,
        &CohortAdmissionRequest {
            family: family.clone(),
            target: target.clone(),
            report: admission,
            members: vec![CohortMember::Admitted {
                realization: version.clone(),
                report: member_report,
                scope: Box::new(scope.clone()),
                supported_mask: mask.clone(),
            }],
            assessed_domain: domain,
        },
        0,
    )
    .await
    .expect("admission");

    let job = JobId::new();
    sqlx::query(
        "INSERT INTO jobs (id, kind, payload, status, attempts, run_after, created_at)
         VALUES (?, 'refit', '{}', 'running', 1, 0, 0)",
    )
    .bind(job.as_str())
    .execute(&mut *conn)
    .await
    .expect("running job");
    let lease = JobLease {
        job: &job,
        attempts: 1,
    };
    let mut dependencies =
        model_store::dependencies(&mut conn, "realization_revision", revision.as_str())
            .await
            .expect("revision dependencies");
    dependencies.extend(
        model_store::dependencies(&mut conn, "report", &member_report.to_hex())
            .await
            .expect("report dependencies"),
    );
    let snapshot = model_store::dependency_snapshot(&mut conn, &dependencies)
        .await
        .expect("snapshot");
    let anchor = model_store::subject_state(&mut conn, &SubjectKey::for_family(&family))
        .await
        .expect("subject state")
        .and_then(|state| state.anchor_revision);
    let scope_key = scope.key();
    let sources = looklab_worker::source_identity::sources().storage();
    let outcome = model_store::select_realization(
        &mut conn,
        &RealizationSelection {
            subject: &subject,
            sources: &sources,
            expected_anchor: anchor,
            use_: ProjectionUse::QualifiedMatch,
            capability: QualificationCapability::NativePrediction,
            scope_key: &scope_key,
            revision: &revision,
            target: &target,
            report: Some(&member_report),
            supersedes: &[],
            expected: ExpectedSelection::Absent,
            lease,
            snapshot: &snapshot,
            observed_pending: PendingGeneration::new(0),
        },
        0,
    )
    .await
    .expect("qualified selection");
    assert!(matches!(outcome, SelectionOutcome::Selected), "{outcome:?}");

    let contributor =
        looklab_schema::ContributorRef::new(credential.as_str()).expect("contributor");
    for image in images {
        let stats = QualifiedImageStats {
            image: looklab_schema::ImageRef::new(image.as_str()).expect("image reference"),
            rms_de: 1.0,
            z: 0.0,
            verdict: DiagnosticVerdict::Accepted,
            reason: None,
            weight_components: DiagnosticWeightComponents {
                look: 1.0,
                body: 1.0,
                contributor: contributor.clone(),
            },
        };
        let written = model_store::write_qualified_image_stats(
            &mut conn,
            &QualifiedImageWrite {
                subject: &subject,
                sources: &sources,
                candidate: &candidate,
                scope_key: &scope_key,
                report: &member_report,
                stats: &stats,
                lease,
                snapshot: &snapshot,
            },
            0,
        )
        .await
        .expect("qualified image stats");
        assert!(
            matches!(written, QualifiedImageOutcome::Written),
            "{written:?}"
        );
    }
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn experimental_only_evidence_leaves_a_qualified_target_unchanged() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let extra = looklab_fit::synth::dataset(&SynthConfig {
        seed: 22,
        images: 8,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = holdout_fixture_credential(worker).await;
    let (_, images) =
        add_reference_contribution(worker, &credential, &dataset, &[0, 1, 2, 3, 4, 5], 100).await;
    set_capture_months(worker, &images, 3).await;
    let qualified_images = fixture_image_ids(6);
    assign_image_ids(worker, &images, &qualified_images).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));

    // Out of the admitted firmware scope; it arrives after v1, so v2 leaves out nothing v1 fitted.
    let (other, images) = add_reference_contribution(worker, &credential, &extra, &[6], 100).await;
    set_capture_months(worker, &images, 4).await;
    sqlx::query("UPDATE contributions SET firmware_version = '1.60' WHERE id = ?")
        .bind(other.as_str())
        .execute(worker.pool())
        .await
        .expect("firmware");

    admit_qualified_realization(worker, &credential, &qualified_images).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM release_reputation_applied
             WHERE look = 'classic-chrome' AND version = 2",
        )
        .await,
        1
    );
    let reputation: f64 = sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
        .bind(credential.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("reputation");
    assert!(
        reputation > 1.2,
        "a qualified release rewards the contributor"
    );
    let applied = count(
        worker,
        "SELECT COUNT(*) FROM release_reputation_applied WHERE look = 'classic-chrome'",
    )
    .await;
    let weights = effective_look_weights(worker, LOOK).await;

    note_native_fixture_arrival(worker).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM release_reputation_applied WHERE look = 'classic-chrome'",
        )
        .await,
        applied
    );

    // Grain is spatial and only "off" is tolerated, so this observation enters no fit.
    let experimental = add_credential(worker, "new", 0.5).await;
    add_contribution_with(
        worker,
        &experimental,
        &extra,
        &[7],
        300,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        r#"[{"key":"grain","step":1,"source":"reproduced"}]"#,
    )
    .await;
    note_native_fixture_arrival(worker).await;
    refit(worker).await;

    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
    assert_eq!(
        count(
            worker,
            "SELECT COUNT(*) FROM release_reputation_applied WHERE look = 'classic-chrome'",
        )
        .await,
        applied
    );
    let unchanged: f64 = sqlx::query_scalar("SELECT reputation FROM credentials WHERE id = ?")
        .bind(credential.as_str())
        .fetch_one(worker.pool())
        .await
        .expect("reputation");
    assert!((unchanged - reputation).abs() < 1e-9);
    assert_eq!(effective_look_weights(worker, LOOK).await, weights);
}

#[cfg(feature = "integration")]
fn fixture_image_ids(count: usize) -> Vec<String> {
    (1..=count)
        .map(|index| uuid::Uuid::from_u128(index as u128).to_string())
        .collect()
}

/// Renames uploaded `images` to `ids`, position by position.
#[cfg(feature = "integration")]
async fn assign_image_ids(worker: &Worker, images: &[String], ids: &[String]) {
    assert_eq!(images.len(), ids.len());
    for (image, id) in images.iter().zip(ids) {
        sqlx::query("UPDATE contribution_images SET id = ? WHERE id = ?")
            .bind(id)
            .bind(image)
            .execute(worker.pool())
            .await
            .expect("image id");
    }
}

/// Uploads images 0-3 at the reference settings and images 4 and 5 at `settings`.
#[cfg(feature = "integration")]
async fn add_controlled_evidence(
    worker: &Worker,
    credential: &CredentialId,
    dataset: &SyntheticDataset,
    settings: &str,
) {
    let (_, reference) =
        add_reference_contribution(worker, credential, dataset, &[0, 1, 2, 3], 100).await;
    let (_, controlled) = add_contribution_with(
        worker,
        credential,
        dataset,
        &[4, 5],
        101,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        settings,
    )
    .await;
    let ids = fixture_image_ids(6);
    assign_image_ids(worker, &reference, &ids[..4]).await;
    assign_image_ids(worker, &controlled, &ids[4..]).await;
}

/// Probe predictions of a published Look version.
#[cfg(feature = "integration")]
fn published_probe_outputs(fixture: &Fixture, version: u32) -> Vec<[f64; 3]> {
    let bytes = std::fs::read(
        fixture
            .site
            .join(format!("data/looks/{LOOK}/{version}.0.0/look.looklab")),
    )
    .expect("published look");
    let look = LookDocument::decode(&bytes)
        .expect("look document")
        .layers
        .expect("native fits have layers");
    looklab_model::probes::v1()
        .probes
        .iter()
        .map(|probe| look.eval(probe.xyz).to_array())
        .collect()
}

#[cfg(feature = "integration")]
fn assert_same_outputs(left: &[[f64; 3]], right: &[[f64; 3]]) {
    assert_eq!(left.len(), right.len());
    for (left, right) in left.iter().zip(right) {
        for channel in 0..3 {
            assert!(
                (left[channel] - right[channel]).abs() < 1.0e-6,
                "{left:?} vs {right:?}"
            );
        }
    }
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn an_experimental_fit_leaves_out_its_diagnostic_quarantine_without_qualified_effects() {
    use looklab_server::model_store::DiagnosticVerdict;

    let diagnostic = fixture().await;
    let reference = fixture().await;
    let config = SynthConfig {
        seed: 21,
        images: 8,
        samples_per_image: 128,
        ..SynthConfig::default()
    };
    let truth = looklab_fit::synth::truth_look(config.seed);
    let other = mislabelled_look(&truth);
    let dataset = looklab_fit::synth::dataset_with(
        &config,
        &truth,
        &LookSelector::Replace {
            image: 3,
            look: &other,
        },
    );
    let ids = fixture_image_ids(8);
    let mut uploads = Vec::new();
    for fixture in [&diagnostic, &reference] {
        let credential = holdout_fixture_credential(&fixture.worker).await;
        let (contribution, images) = add_contribution(
            &fixture.worker,
            &credential,
            &dataset,
            &(0..8).collect::<Vec<_>>(),
            100,
        )
        .await;
        assign_image_ids(&fixture.worker, &images, &ids).await;
        uploads.push((credential, contribution, ids.clone()));
    }
    let (credential, contribution, images) = &uploads[0];
    run_consistency(&diagnostic.worker, contribution).await;
    assert_eq!(
        diagnostic_verdicts(&diagnostic.worker)
            .await
            .get(&images[3]),
        Some(&DiagnosticVerdict::Quarantined)
    );
    assert_eq!(
        diagnostic_verdicts(&diagnostic.worker)
            .await
            .get(&images[0]),
        Some(&DiagnosticVerdict::Accepted)
    );
    // The reference leaves the same image out through an authoritative quarantine.
    sqlx::query("UPDATE contribution_images SET status = 'quarantined' WHERE id = ?")
        .bind(&uploads[1].2[3])
        .execute(reference.worker.pool())
        .await
        .expect("authoritative quarantine");

    refit(&diagnostic.worker).await;
    refit(&reference.worker).await;
    assert_eq!(family_head_version(&diagnostic.worker, LOOK).await, Some(1));
    assert_eq!(family_head_version(&reference.worker, LOOK).await, Some(1));
    assert_same_outputs(
        &published_probe_outputs(&diagnostic, 1),
        &published_probe_outputs(&reference, 1),
    );

    let worker = &diagnostic.worker;
    assert!(qualified_verdicts(worker).await.is_empty());
    assert_eq!(
        image_field(worker, &images[3], "status").await.as_deref(),
        Some("pending")
    );
    assert_eq!(
        count(worker, "SELECT COUNT(*) FROM release_reputation_applied").await,
        0
    );
    assert_eq!(reputation_of(worker, credential).await, 1.2);
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_diagnostic_quarantine_after_an_experimental_release_refits_without_the_image() {
    use looklab_server::model_store::DiagnosticVerdict;

    let diagnostic = fixture().await;
    let config = SynthConfig {
        seed: 21,
        images: 24,
        samples_per_image: 64,
        ..SynthConfig::default()
    };
    let truth = looklab_fit::synth::truth_look(config.seed);
    // A clear outlier (quarantined) whose removal from 24 images stays within the drift gate.
    let mut other = truth.clone();
    for value in &mut other.color.r.volume {
        *value += 8.0;
    }
    for value in &mut other.color.g.volume {
        *value += 0.14;
    }
    let dataset = looklab_fit::synth::dataset_with(
        &config,
        &truth,
        &LookSelector::Replace {
            image: 3,
            look: &other,
        },
    );
    let ids = fixture_image_ids(24);
    let worker = &diagnostic.worker;
    let credential = holdout_fixture_credential(worker).await;
    let (contribution, images) = add_contribution(
        worker,
        &credential,
        &dataset,
        &(0..24).collect::<Vec<_>>(),
        100,
    )
    .await;
    set_capture_months(worker, &images, 3).await;
    assign_image_ids(worker, &images, &ids).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    let reference = fork_fixture(&diagnostic).await;

    // Scoring alone schedules the refit that leaves the image out.
    run_consistency(worker, &contribution).await;
    assert_eq!(
        diagnostic_verdicts(worker).await.get(&ids[3]),
        Some(&DiagnosticVerdict::Quarantined)
    );
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));

    sqlx::query("UPDATE contribution_images SET status = 'quarantined' WHERE id = ?")
        .bind(&ids[3])
        .execute(reference.worker.pool())
        .await
        .expect("authoritative quarantine");
    note_native_fixture_arrival(&reference.worker).await;
    refit(&reference.worker).await;
    assert_eq!(family_head_version(&reference.worker, LOOK).await, Some(2));
    assert_same_outputs(
        &published_probe_outputs(&diagnostic, 2),
        &published_probe_outputs(&reference, 2),
    );

    // Rescoring to the same verdicts leaves the fit clean.
    run_consistency(worker, &contribution).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(2));
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn a_qualified_fit_waits_for_scoring_and_consumes_only_images_scored_under_its_version() {
    let held = fixture().await;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let ids = fixture_image_ids(6);
    let worker = &held.worker;
    let credential = holdout_fixture_credential(worker).await;
    let (contribution, images) =
        add_reference_contribution(worker, &credential, &dataset, &[0, 1, 2, 3, 4], 100).await;
    set_capture_months(worker, &images, 3).await;
    assign_image_ids(worker, &images, &ids[..5]).await;
    refit(worker).await;
    assert_eq!(family_head_version(worker, LOOK).await, Some(1));
    let (_, late) = add_reference_contribution(worker, &credential, &dataset, &[5], 200).await;
    set_capture_months(worker, &late, 4).await;
    assign_image_ids(worker, &late, &ids[5..]).await;
    let reference = fork_fixture(&held).await;

    // Image 5 holds no verdict from the admitted version.
    admit_qualified_realization(worker, &credential, &ids[..5]).await;
    let scoring = held
        .worker
        .enqueue(
            &JobPayload::ConsistencyScore {
                contribution_id: contribution.clone(),
            },
            i64::MAX / 2,
        )
        .await
        .expect("pending scoring");
    refit(&held.worker).await;
    assert_eq!(family_head_version(&held.worker, LOOK).await, Some(1));
    assert_eq!(
        count(&held.worker, "SELECT COUNT(*) FROM model_calibration_schedule WHERE waiting_reason = 'qualified_scoring'").await,
        1
    );
    sqlx::query("UPDATE jobs SET status = 'failed' WHERE id = ?")
        .bind(scoring.as_str())
        .execute(held.worker.pool())
        .await
        .expect("failed scoring");
    sqlx::query("UPDATE model_calibration_schedule SET next_due = 0 WHERE waiting_reason = 'qualified_scoring'")
        .execute(held.worker.pool()).await.unwrap();
    refit(&held.worker).await;
    assert_eq!(family_head_version(&held.worker, LOOK).await, Some(2));
    let target = looklab_schema::FamilyTargetId {
        family: looklab_schema::LookId::new(LOOK).unwrap(),
        version: looklab_schema::TargetVersion::new(2).unwrap(),
    };
    let image_target = |id: &str| {
        looklab_schema::DependencyTarget::image(&looklab_schema::ImageRef::new(id).unwrap())
    };
    let revisions = looklab_server::model_store::realization_revisions(
        &mut held.worker.pool().acquire().await.unwrap(),
        Some(&realization_subject()),
    )
    .await
    .unwrap();
    let revision = revisions
        .iter()
        .find(|revision| {
            revision.target == target
                && revision.estimator
                    == looklab_server::model_store::RealizationEstimator::FamilyUpdate
        })
        .expect("qualified family-update realization");
    let scored = image_target(&ids[0]);
    let unscored = image_target(&ids[5]);
    assert!(
        revision
            .dependencies
            .iter()
            .any(|dependency| dependency.target == scored)
    );
    assert!(
        revision
            .dependencies
            .iter()
            .all(|dependency| dependency.target != unscored)
    );

    // The reference scores image 5 and leaves it out through an authoritative quarantine.
    admit_qualified_realization(&reference.worker, &credential, &ids).await;
    sqlx::query("UPDATE contribution_images SET status = 'quarantined' WHERE id = ?")
        .bind(&ids[5])
        .execute(reference.worker.pool())
        .await
        .expect("authoritative quarantine");
    refit(&reference.worker).await;
    assert_eq!(family_head_version(&reference.worker, LOOK).await, Some(2));

    assert_same_outputs(
        &published_probe_outputs(&held, 2),
        &published_probe_outputs(&reference, 2),
    );
}

#[tokio::test]
async fn epochs_of_one_family_stay_distinct_realizations() {
    let fixture = fixture().await;
    install_two_epoch_snapshot(&fixture.worker).await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "seeder", 1.2).await;
    add_contribution(worker, &credential, &dataset, &[0], 100).await;
    let (second, _) = add_contribution(worker, &credential, &dataset, &[1], 200).await;
    sqlx::query("UPDATE contributions SET firmware_version = '2.50' WHERE id = ?")
        .bind(second.as_str())
        .execute(worker.pool())
        .await
        .expect("firmware");

    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(LOOK).expect("look");
    let pools = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools");
    assert_eq!(pools.len(), 2);
    for pool in &pools {
        assert_eq!(pool.realization.body, body);
        assert_eq!(pool.realization.native_sim.as_str(), SIM);
        assert!(
            pool.images
                .iter()
                .all(|image| image.realization == pool.realization)
        );
    }
    let epochs: std::collections::BTreeSet<u32> = pools
        .iter()
        .map(|pool| pool.realization.epoch.get())
        .collect();
    assert_eq!(epochs, std::collections::BTreeSet::from([1, 2]));
    assert_eq!(pools.iter().map(|pool| pool.images.len()).sum::<usize>(), 2);
}

#[tokio::test]
async fn combined_family_weights_cap_across_realizations() {
    let fixture = fixture().await;
    install_two_epoch_snapshot(&fixture.worker).await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 21,
        images: 6,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let trusted = add_credential(worker, "seeder", 1.2).await;
    sqlx::query(
        "INSERT INTO grants (id, subject_credential, role_or_tier, granted_by, reason, granted_at)
         VALUES (?, ?, 'seeder', 'admin', 'fixture', 0)",
    )
    .bind(uuid::Uuid::new_v4().to_string())
    .bind(trusted.as_str())
    .execute(worker.pool())
    .await
    .expect("trusted scope");
    add_contribution(worker, &trusted, &dataset, &[0], 100).await;
    let experimental = add_credential(worker, "new", 0.5).await;
    let (contribution, _) =
        add_contribution(worker, &experimental, &dataset, &[0, 1, 2, 3, 4, 5], 200).await;
    sqlx::query("UPDATE contributions SET firmware_version = '2.50' WHERE id = ?")
        .bind(contribution.as_str())
        .execute(worker.pool())
        .await
        .expect("firmware");

    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(LOOK).expect("look");
    let pools = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools");
    assert_eq!(pools.len(), 2);
    let params = looklab_trust::TrustParams::default();
    let root = looklab_worker::weights::RootWeights::default();
    let experimental_ids: std::collections::BTreeSet<_> = pools
        .iter()
        .filter(|pool| pool.realization.epoch.get() == 2)
        .flat_map(|pool| pool.images.iter().map(|image| image.image.id))
        .collect();
    let separate: f64 = pools
        .iter()
        .filter(|pool| pool.realization.epoch.get() == 2)
        .map(|pool| {
            looklab_worker::weights::weigh(
                pool,
                &params,
                &root,
                &looklab_worker::weights::ConsistencyScores::default(),
            )
            .expect("weights")
            .images
            .iter()
            .map(|entry| entry.look_weight)
            .sum::<f64>()
        })
        .sum();
    let combined = looklab_worker::weights::weigh_family(
        &pools,
        &params,
        &root,
        &looklab_worker::weights::ConsistencyScores::default(),
    )
    .expect("combined weights");
    let combined_experimental: f64 = combined
        .images
        .iter()
        .filter(|entry| experimental_ids.contains(&entry.image))
        .map(|entry| entry.look_weight)
        .sum();
    assert!(
        combined_experimental < separate - 1.0e-9,
        "combined {combined_experimental} separate {separate}"
    );
    let total: f64 = combined.images.iter().map(|row| row.look_weight).sum();
    assert!(combined_experimental > 0.0);
    assert!(combined_experimental <= params.new_group_cap * total + 1e-12);
}

#[tokio::test]
async fn uncapped_rows_keep_their_weights_across_realizations_and_bodies() {
    use looklab_worker::{pool, weights};

    let fixture = fixture_with(true, |config| {
        std::fs::write(config.transforms.join("fujifilm-x-t4.yaml"), TRANSFORM)
            .expect("second body transform");
    })
    .await;
    let worker = &fixture.worker;
    let mut dataset = looklab_fit::synth::dataset(&SynthConfig {
        images: 4,
        samples_per_image: 100,
        ..SynthConfig::default()
    });
    for (points, y) in dataset.points.iter_mut().zip([0.02, 0.08, 0.18, 0.02]) {
        points.fill(looklab_color::Xyz::from_array([y, y, y]));
    }
    let credential = add_credential(worker, "seeder", 1.2).await;
    for (body, sim, indices) in [
        ("fujifilm/x-t4", SIM, &[0, 1][..]),
        ("fujifilm/x-t4", "astia", &[2][..]),
        (BODY, SIM, &[3][..]),
    ] {
        insert_contribution_for(
            worker,
            &credential,
            &dataset,
            indices,
            200,
            ContributionKind::Library,
            ContributionIntent::Native,
            None,
            "[]",
            None,
            None,
            body,
            sim,
        )
        .await;
    }
    let mut pools = Vec::new();
    for (body, look) in [
        ("fujifilm/x-t4", LOOK),
        ("fujifilm/x-t4", "astia"),
        (BODY, LOOK),
    ] {
        pools.extend(
            pool::build_all(
                worker.pool(),
                worker.config(),
                &BodyId::new(body).expect("body"),
                &LookSlug::new(look).expect("look"),
                &pool::EvidenceScope::Experimental,
            )
            .await
            .expect("pools"),
        );
    }
    assert_eq!(pools.len(), 3);
    let params = looklab_trust::TrustParams::default();
    let root = weights::RootWeights::default();
    let scores = weights::ConsistencyScores::default();
    let standalone = weights::weigh_family(&pools[..1], &params, &root, &scores).expect("weights");
    assert_eq!(standalone.images.len(), 2);
    assert!(standalone.images.iter().all(|row| row.look_weight > 0.0));
    for count in [2, 3] {
        pool::resolve_contributors(pools[..count].iter_mut()).expect("contributor graph");
        let pooled =
            weights::weigh_family(&pools[..count], &params, &root, &scores).expect("weights");
        for expected in &standalone.images {
            let actual = pooled.get(&expected.image).expect("retained evidence");
            assert_eq!(actual.look_weight.to_bits(), expected.look_weight.to_bits());
            assert_eq!(actual.body_weight.to_bits(), expected.body_weight.to_bits());
            assert_eq!(actual.per_region, expected.per_region);
            assert!(!actual.native_pooled_cap && !actual.published_pooled_cap);
        }
    }
}

#[tokio::test]
async fn body_pool_counts_raw_rerenders_across_sims_as_one_capture() {
    use looklab_worker::{pool, weights};

    let fixture = fixture_with(true, |config| {
        std::fs::write(config.transforms.join("fujifilm-x-t4.yaml"), TRANSFORM)
            .expect("body transform");
    })
    .await;
    let worker = &fixture.worker;
    let mut dataset = looklab_fit::synth::dataset(&SynthConfig {
        images: 2,
        samples_per_image: 100,
        ..SynthConfig::default()
    });
    let sample = &dataset.images[0].samples;
    let mut header = sample.header().clone();
    header.rerender_group = Some(looklab_upload::RerenderGroupId::new([1; 16]));
    dataset.images[0].samples = SampleSet::new(
        header,
        sample.in_rgb().to_vec(),
        sample.out_rgb().to_vec(),
        sample.density_w().to_vec(),
        sample.flags().to_vec(),
    )
    .expect("rerender samples")
    .into();
    let credential = add_credential(worker, "seeder", 1.2).await;
    for (sim, index) in [(SIM, 0), ("astia", 0), ("velvia", 1)] {
        insert_contribution_for(
            worker,
            &credential,
            &dataset,
            &[index],
            100 + index as i64,
            ContributionKind::Library,
            ContributionIntent::Native,
            None,
            "[]",
            None,
            None,
            "fujifilm/x-t4",
            sim,
        )
        .await;
    }
    let mut pools = Vec::new();
    for family in [LOOK, "astia", "velvia"] {
        pools.extend(
            pool::build_all(
                worker.pool(),
                worker.config(),
                &BodyId::new("fujifilm/x-t4").expect("body"),
                &LookSlug::new(family).expect("look"),
                &pool::EvidenceScope::Experimental,
            )
            .await
            .expect("pools"),
        );
    }
    assert_eq!(pools.len(), 3);
    pool::resolve_contributors(pools.iter_mut()).expect("contributor graph");
    let params = looklab_trust::TrustParams::default();
    let root = weights::RootWeights::default();
    let scores = weights::ConsistencyScores::default();
    let standalone: Vec<_> = pools
        .iter()
        .map(|pool| {
            let report = weights::weigh(pool, &params, &root, &scores).expect("weights");
            assert_eq!(report.images.len(), 1);
            report.images.into_iter().next().unwrap()
        })
        .collect();
    let pooled = weights::weigh_family(&pools, &params, &root, &scores).expect("pooled weights");
    let [first, rerender, independent] = [&standalone[0], &standalone[1], &standalone[2]]
        .map(|row| pooled.get(&row.image).expect("retained evidence"));
    assert!(first.look_weight > 0.0 && rerender.look_weight > 0.0);
    assert!((first.look_weight + rerender.look_weight - standalone[0].look_weight).abs() < 1e-12);
    assert!((first.body_weight + rerender.body_weight - standalone[0].body_weight).abs() < 1e-12);
    assert!(first.native_pooled_cap && rerender.native_pooled_cap);
    assert!(first.published_pooled_cap && rerender.published_pooled_cap);
    assert_eq!(
        independent.look_weight.to_bits(),
        standalone[2].look_weight.to_bits()
    );
    assert_eq!(
        independent.body_weight.to_bits(),
        standalone[2].body_weight.to_bits()
    );
    assert!(!independent.native_pooled_cap && !independent.published_pooled_cap);
}

#[test]
fn evidence_observation_merge_rejects_conflicting_generations() {
    use looklab_schema::{
        DependencyGeneration, DependencyKind, DependencyRef, DependencyTarget, StandingRef,
    };
    let standing = StandingRef::new("00000000-0000-0000-0000-000000000000").expect("standing");
    let dependency = DependencyRef::required(
        DependencyKind::Standing,
        DependencyTarget::standing(&standing),
    );
    let observation = |generation| looklab_worker::pool::EvidenceObservation {
        snapshot_version: looklab_upload::CommunitySnapshotVersion::new(0),
        dependencies: vec![DependencyGeneration {
            dependency: dependency.clone(),
            generation,
        }],
        root_admissions: Vec::new(),
        identity_links: Vec::new(),
        native_contributors: std::collections::BTreeMap::new(),
        published_contributors: std::collections::BTreeMap::new(),
    };
    let left = observation(0);
    let right = observation(1);
    assert!(
        looklab_worker::pool::EvidenceObservation::merge([&left, &right]).is_err(),
        "conflicting observations were merged"
    );
}

#[tokio::test]
async fn ineligible_serial_bridge_does_not_merge_admitted_contributors() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 43,
        images: 3,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let a = add_credential(worker, "seeder", 1.2).await;
    let b = add_credential(worker, "seeder", 1.2).await;
    let bridge = add_credential(worker, "seeder", 1.2).await;
    let (ca, _) = add_contribution(worker, &a, &dataset, &[0], 100).await;
    let (cb, _) = add_contribution(worker, &b, &dataset, &[1], 101).await;
    let unknown = r#"[{"key":"bogus","step":0,"source":"reproduced"}]"#;
    let (ce1, _) = add_contribution_with(
        worker,
        &bridge,
        &dataset,
        &[2],
        102,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        unknown,
    )
    .await;
    let (ce2, _) = add_contribution_with(
        worker,
        &bridge,
        &dataset,
        &[2],
        103,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        unknown,
    )
    .await;
    let (ce3, _) = add_contribution(worker, &bridge, &dataset, &[2], 104).await;
    for (id, serial) in [(&ca, 1_u8), (&ce1, 1), (&cb, 2), (&ce2, 2), (&ce3, 3)] {
        sqlx::query("UPDATE contributions SET serial_hmac = ? WHERE id = ?")
            .bind([serial; 32].to_vec())
            .bind(id.as_str())
            .execute(worker.pool())
            .await
            .expect("serial");
    }
    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(LOOK).expect("look");
    let (_, observation, _, _) = observe_worker_pool(worker, &body, &look).await;
    let a = looklab_server::admin::trust_id(&a).expect("trust a");
    let b = looklab_server::admin::trust_id(&b).expect("trust b");
    let bridge = looklab_server::admin::trust_id(&bridge).expect("trust bridge");
    assert_ne!(
        observation.contributor(looklab_worker::pool::EvidenceStage::Native, a),
        observation.contributor(looklab_worker::pool::EvidenceStage::Native, b),
        "ineligible bridge merged native contributors"
    );
    assert_ne!(
        observation.contributor(looklab_worker::pool::EvidenceStage::Native, bridge),
        observation.contributor(looklab_worker::pool::EvidenceStage::Native, a),
        "ineligible serial links on an eligible credential merged native contributors"
    );
    assert_ne!(
        observation.contributor(looklab_worker::pool::EvidenceStage::Published, bridge),
        observation.contributor(looklab_worker::pool::EvidenceStage::Published, a),
        "ineligible bridge joined the published graph"
    );
}

#[tokio::test]
async fn union_contributor_graph_is_shared_across_pools() {
    let fixture = fixture().await;
    install_two_epoch_snapshot(&fixture.worker).await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 49,
        images: 2,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let a = add_credential(worker, "seeder", 1.2).await;
    let b = add_credential(worker, "seeder", 1.2).await;
    let c = add_credential(worker, "seeder", 1.2).await;
    let (ca, _) = add_contribution(worker, &a, &dataset, &[0], 100).await;
    let (cb1, _) = add_contribution(worker, &b, &dataset, &[1], 101).await;
    let (cb2, _) = add_contribution(worker, &b, &dataset, &[0], 102).await;
    let (cc, _) = add_contribution(worker, &c, &dataset, &[1], 103).await;
    for (id, serial) in [(&ca, 1_u8), (&cb1, 1), (&cb2, 1), (&cc, 2)] {
        sqlx::query("UPDATE contributions SET serial_hmac = ? WHERE id = ?")
            .bind([serial; 32].to_vec())
            .bind(id.as_str())
            .execute(worker.pool())
            .await
            .expect("serial");
    }
    sqlx::query("UPDATE contributions SET firmware_version = '2.50' WHERE id = ?")
        .bind(cb2.as_str())
        .execute(worker.pool())
        .await
        .expect("firmware");
    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(LOOK).expect("look");
    let all = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        &body,
        &look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools");
    let realizations: std::collections::BTreeSet<_> =
        all.iter().map(|pool| pool.realization.clone()).collect();
    assert!(realizations.len() >= 2, "expected two realizations");
    let mut pools = Vec::new();
    for realization in realizations {
        pools.push(
            looklab_worker::pool::build(
                worker.pool(),
                worker.config(),
                &body,
                &look,
                &realization,
                &looklab_worker::pool::EvidenceScope::Experimental,
            )
            .await
            .expect("pool"),
        );
    }
    looklab_worker::pool::resolve_contributors(&mut pools).expect("resolve");
    let a = looklab_server::admin::trust_id(&a).expect("trust a");
    let b = looklab_server::admin::trust_id(&b).expect("trust b");
    let c = looklab_server::admin::trust_id(&c).expect("trust c");
    for pool in &pools {
        assert_eq!(
            pool.observation
                .contributor(looklab_worker::pool::EvidenceStage::Native, b),
            pool.observation
                .contributor(looklab_worker::pool::EvidenceStage::Native, a),
            "a pool used a different union graph"
        );
        assert_ne!(
            pool.observation
                .contributor(looklab_worker::pool::EvidenceStage::Native, c),
            pool.observation
                .contributor(looklab_worker::pool::EvidenceStage::Native, a),
            "uncoupled control merged"
        );
    }
    let merged = looklab_worker::pool::EvidenceObservation::merge(
        pools.iter().map(|pool| &pool.observation),
    )
    .expect("union graphs must not conflict");
    assert_eq!(
        merged.contributor(looklab_worker::pool::EvidenceStage::Native, b),
        merged.contributor(looklab_worker::pool::EvidenceStage::Native, a)
    );
}

#[tokio::test]
#[cfg(feature = "integration")]
async fn credential_exclusion_changes_only_dependent_fit_inputs_and_is_reversible() {
    use looklab_publish::CredentialEvidenceAction::{Exclude, Restore};
    use looklab_schema::{
        BodyStateStage, CandidateSafety, FamilyTargetId, LookId, ModelSubject, RealizationStatus,
        RealizationVersion, SafetyCheck, TargetVersion,
    };
    use looklab_server::admin::{self, ManifestArtifact, VersionStatus};
    use looklab_server::model_store::{
        self, NewRealizationRevision, RealizationEstimator, RealizationStage,
    };
    use looklab_trust::{Actor, TrustParams, VersionId};
    use looklab_worker::pool::{self, EvidenceScope, EvidenceStage};
    use looklab_worker::weights;

    let fixture = fixture().await;
    let worker = &fixture.worker;
    let db = worker.pool();
    install_two_epoch_snapshot(worker).await;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 49,
        images: 6,
        samples_per_image: 128,
        ..SynthConfig::default()
    });
    let excluded = add_credential(worker, "endorsed", 1.2).await;
    let linked = add_credential(worker, "seeder", 0.9).await;
    for (epoch, firmware) in [(1, FIRMWARE), (2, "2.50")] {
        for (credential, indices) in [(&excluded, &[0, 1, 2]), (&linked, &[3, 4, 5])] {
            let (id, _) = add_contribution(worker, credential, &dataset, indices, epoch).await;
            sqlx::query(
                "UPDATE contributions SET serial_hmac = ?, firmware_version = ? WHERE id = ?",
            )
            .bind([17_u8; 32].as_slice())
            .bind(firmware)
            .bind(id.as_str())
            .execute(db)
            .await
            .expect("fixture identity");
        }
    }
    insert_contribution_for(
        worker,
        &linked,
        &dataset,
        &[3, 4, 5],
        3,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        "[]",
        None,
        None,
        BODY,
        "provia",
    )
    .await;
    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(LOOK).expect("look");
    let control_look = LookSlug::new("provia").expect("look");
    let before = pool::build_all(
        db,
        worker.config(),
        &body,
        &look,
        &EvidenceScope::Experimental,
    )
    .await
    .expect("initial pools");
    assert_eq!(before.len(), 2, "fixture must cover both epochs");
    let control = pool::build_all(
        db,
        worker.config(),
        &body,
        &control_look,
        &EvidenceScope::Experimental,
    )
    .await
    .expect("control pool");
    assert_eq!(control.len(), 1);

    let fit = |pool: &pool::LookPool| {
        let scores = weights::ConsistencyScores::new();
        let weighted = weights::weigh(
            pool,
            &TrustParams::default(),
            &weights::RootWeights::default(),
            &scores,
        )
        .expect("weights");
        let inputs = weighted
            .fit_entries(pool)
            .into_iter()
            .map(|(index, weight)| (pool.images[index].image.id, weight))
            .collect::<Vec<_>>();
        let contributors = weights::contributor_index(pool, &scores);
        let images = weights::fit_images(pool, &weighted, &contributors);
        let result = looklab_fit::fit(
            &images,
            &looklab_fit::FitOptions {
                max_sweeps: 4,
                hessian_samples: 64,
                run_gcv: false,
                fit_residual: false,
                ..Default::default()
            },
        )
        .expect("synthetic fit");
        let document = LookDocument::from_look(
            looklab_model::file::identity(pool.look.as_str(), "1.0.0").expect("identity"),
            result.look,
        )
        .expect("Look artifact");
        (inputs, document.encode().expect("artifact bytes"))
    };
    let baseline: Vec<_> = before.iter().map(fit).collect();
    assert!(baseline.iter().all(|(inputs, _)| inputs.len() == 6));
    let control_artifact = fit(&control[0]).1;
    for (slug, artifact) in [(&look, &baseline[0].1), (&control_look, &control_artifact)] {
        let hash = looklab_worker::db::hex(&Sha256::digest(artifact));
        std::fs::write(worker.config().blobs.join(&hash), artifact).expect("Look blob");
        admin::write_version_manifest(
            db,
            slug,
            VersionId::new(1),
            VersionStatus::Published,
            &[ManifestArtifact {
                name: "look.looklab".to_owned(),
                sha256: hash,
            }],
            &[],
        )
        .await
        .expect("published synthetic fit");
    }

    let mut conn = db.acquire().await.expect("connection");
    let version = model_store::reserve_body_state(&mut conn, &body, BodyStateStage::Native, 0)
        .await
        .expect("state reservation");
    model_store::insert_body_state(
        &mut conn,
        &observation_body_state(&body, BodyStateStage::Native, version, Vec::new()),
        &[],
        0,
    )
    .await
    .expect("body state");
    let fit_job = looklab_server::JobId::new();
    sqlx::query(
        "INSERT INTO jobs (id, kind, payload, status, attempts, run_after, created_at)
         VALUES (?, 'nightly_refit', '{}', 'running', 1, 0, 0)",
    )
    .bind(fit_job.as_str())
    .execute(&mut *conn)
    .await
    .expect("fit job lease");
    let safety = CandidateSafety {
        numerical: SafetyCheck::Passed,
        release_gates: SafetyCheck::Passed,
    };
    let mut affected = Vec::new();
    for (slug, pools) in [(&look, &before), (&control_look, &control)] {
        let family = LookId::new(slug.as_str()).expect("family");
        let target = FamilyTargetId {
            family: family.clone(),
            version: TargetVersion::new(1).expect("target version"),
        };
        let dependencies = pool::stage_dependencies(pools, EvidenceStage::Native);
        let snapshot = model_store::dependency_snapshot(&mut conn, &dependencies)
            .await
            .expect("dependency snapshot");
        let selection = model_store::seed_family_target(
            &mut conn,
            &model_store::FamilySeed {
                family: &family,
                sources: &looklab_worker::source_identity::sources().storage(),
                expected_anchor: None,
                target: &target,
                safety,
                source_limited: true,
                seed_bodies: std::slice::from_ref(&body),
                dependencies: &dependencies,
                lease: model_store::JobLease {
                    job: &fit_job,
                    attempts: 1,
                },
                snapshot: &snapshot,
                observed_pending: looklab_schema::PendingGeneration::new(0),
            },
            0,
        )
        .await
        .expect("published family");
        assert!(matches!(
            selection,
            model_store::FamilySelectionOutcome::Selected
        ));
        if slug == &look {
            affected.push(
                ModelSubject::SharedFamily { family }
                    .key()
                    .as_str()
                    .to_owned(),
            );
        }
    }
    for entry in before.iter().chain(&control) {
        let target = FamilyTargetId {
            family: LookId::new(entry.look.as_str()).expect("family"),
            version: TargetVersion::new(1).expect("target version"),
        };
        let dependencies = pool::stage_dependencies([entry], EvidenceStage::Native);
        model_store::insert_realization_revision(
            &mut conn,
            &NewRealizationRevision {
                subject: &entry.realization,
                version: RealizationVersion::new(1).expect("realization version"),
                stage: RealizationStage::Native,
                estimator: RealizationEstimator::Conditional,
                target: &target,
                body_state_version: version,
                input_transform_version: 1,
                realization_params_version: 1,
                control_response_version: 1,
                clip_k: 0.03,
                fit_sample_counts: None,
                status: RealizationStatus::Candidate,
                status_reason: None,
                safety,
                artifacts: &[],
                dependencies: &dependencies,
            },
            0,
        )
        .await
        .expect("stored fit dependencies");
    }
    drop(conn);
    affected.sort();

    let review = admin::review_credential_evidence(db, Actor::Cli, &excluded)
        .await
        .expect("candidate review");
    assert_eq!(
        review
            .serial_candidates
            .iter()
            .map(|candidate| &candidate.credential)
            .collect::<Vec<_>>(),
        [&linked]
    );
    for (action, generation) in [(Exclude, 1_i64), (Restore, 2)] {
        admin::set_credential_evidence(db, Actor::Cli, &excluded, action, "synthetic fixture")
            .await
            .expect("moderation");
        let pending: Vec<(String, i64)> = sqlx::query_as(
            "SELECT subject_key, generation FROM model_pending_work ORDER BY subject_key",
        )
        .fetch_all(db)
        .await
        .expect("pending subjects");
        assert_eq!(
            pending,
            affected
                .iter()
                .cloned()
                .map(|key| (key, generation))
                .collect::<Vec<_>>()
        );
        let review = admin::review_credential_evidence(db, Actor::Cli, &excluded)
            .await
            .expect("eligibility");
        assert_eq!(review.selected.excluded_at.is_some(), action == Exclude);
        assert!(
            review
                .serial_candidates
                .iter()
                .all(|candidate| candidate.excluded_at.is_none())
        );
        let current = pool::build_all(
            db,
            worker.config(),
            &body,
            &look,
            &EvidenceScope::Experimental,
        )
        .await
        .expect("new pools");
        assert_eq!(current.len(), before.len());
        for (index, entry) in current.iter().enumerate() {
            if action == Exclude {
                assert_eq!(entry.images.len(), 3);
                assert!(
                    entry
                        .images
                        .iter()
                        .all(|image| image.credential.id == linked)
                );
                assert_ne!(fit(entry).1, baseline[index].1);
            } else {
                assert_eq!(fit(entry), baseline[index]);
            }
        }
        let standing: (String, f64) =
            sqlx::query_as("SELECT tier, reputation FROM credentials WHERE id = ?")
                .bind(excluded.as_str())
                .fetch_one(db)
                .await
                .expect("standing");
        assert_eq!(standing, ("endorsed".to_owned(), 1.2));
    }
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT json_extract(payload, '$.action') FROM audit_log
         WHERE type = 'credential_evidence_moderated' AND json_extract(payload, '$.subject') = ?
         ORDER BY seq",
    )
    .bind(excluded.as_str())
    .fetch_all(db)
    .await
    .expect("audit");
    assert_eq!(actions, ["exclude", "restore"]);
}

#[tokio::test]
async fn unsupported_output_encoding_does_not_change_qualified_pins() {
    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 47,
        images: 3,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "seeder", 1.2).await;
    let (_, daylight) = add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[0],
        100,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        REFERENCE_SETTINGS,
    )
    .await;
    let (_, tungsten) = add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[1],
        101,
        ContributionKind::Library,
        ContributionIntent::Native,
        None,
        REFERENCE_SETTINGS,
    )
    .await;
    let image = &tungsten[0];
    let hash: Vec<u8> =
        sqlx::query_scalar("SELECT samples_hash FROM contribution_images WHERE id = ?")
            .bind(image)
            .fetch_one(worker.pool())
            .await
            .expect("hash");
    let path = worker.config().blobs.join(hex(&hash));
    let samples = looklab_samples::decode(&std::fs::read(&path).expect("blob")).expect("decode");
    let mut header = samples.header().clone();
    header.output_space = looklab_samples::OutputSpace::AdobeRgb;
    let set = SampleSet::new(
        header,
        samples.in_rgb().to_vec(),
        samples.out_rgb().to_vec(),
        samples.density_w().to_vec(),
        samples.flags().to_vec(),
    )
    .expect("sample set");
    let bytes = encode(&set).expect("encode");
    let new_hash: [u8; 32] = Sha256::digest(&bytes).into();
    std::fs::write(worker.config().blobs.join(hex(&new_hash)), &bytes).expect("blob");
    sqlx::query("UPDATE contribution_images SET samples_hash = ? WHERE id = ?")
        .bind(new_hash.as_slice())
        .bind(image)
        .execute(worker.pool())
        .await
        .expect("image hash");
    sqlx::query(
        "INSERT INTO blobs (hash, ref_count) VALUES (?, 1)
         ON CONFLICT(hash) DO UPDATE SET ref_count = ref_count + 1",
    )
    .bind(new_hash.as_slice())
    .execute(worker.pool())
    .await
    .expect("blob row");
    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(LOOK).expect("look");
    let mut mask = looklab_schema::SupportedMask::new();
    for index in 0..288 {
        mask.insert(looklab_schema::CellId::new(format!("cell-{index}")).expect("cell"));
    }
    let scope = looklab_worker::pool::EvidenceScope::Qualified {
        report: looklab_schema::ReportScope {
            points: vec![looklab_schema::AssessedPoint {
                settings: looklab_schema::SettingCombination::new(),
                firmware: None,
                wb_mode: None,
            }],
            combination_basis: looklab_schema::CombinationBasis::Enumerated,
            defaults_assessed: true,
            output_encoding: looklab_schema::OutputEncoding::Srgb,
            colour_cells: Vec::new(),
            exposure_cells: Vec::new(),
            assessed_bodies: vec![body.clone()],
            assessed_domain: looklab_schema::DomainId::new("supported-probes").expect("domain"),
        },
        mask,
        pinned: looklab_worker::assessment::PinnedModes {
            firmware: vec![looklab_schema::FirmwareId {
                body: body.clone(),
                epoch: looklab_schema::ControlEpochId::new(1),
                version: "1.50".parse().expect("firmware"),
            }],
            wb_modes: vec![looklab_schema::WbModeKey::new("Daylight").expect("wb")],
        },
    };
    let pools =
        looklab_worker::pool::build_all(worker.pool(), worker.config(), &body, &look, &scope)
            .await
            .expect("pools");
    let images = &pools[0].images;
    let day = images
        .iter()
        .find(|entry| entry.image.id.as_str() == daylight[0].as_str())
        .expect("daylight");
    assert!(day.is_eligible(), "daylight became out of scope");
    let tungsten = images
        .iter()
        .find(|entry| entry.image.id.as_str() == tungsten[0].as_str())
        .expect("tungsten");
    assert!(matches!(
        tungsten.eligibility,
        looklab_worker::pool::EvidenceEligibility::Ineligible(_)
    ));
}

fn observation_body_state(
    body: &BodyId,
    stage: looklab_schema::BodyStateStage,
    version: looklab_schema::BodyStateVersion,
    dependencies: Vec<looklab_schema::DependencyRef>,
) -> looklab_schema::BodyStateRecord {
    use looklab_schema::{ArtifactBinding, ArtifactRole, BodyStatePins, Sha256Hex};
    let binding = |role| ArtifactBinding {
        sha256: Sha256Hex::from_bytes([9; 32]),
        role,
    };
    looklab_schema::BodyStateRecord {
        body: body.clone(),
        version,
        stage,
        pins: BodyStatePins {
            profile: Some(binding(ArtifactRole::CalibrationProfile)),
            input_transform: binding(ArtifactRole::InputTransform),
            body_params: binding(ArtifactRole::BodyRealizationParams),
            gauge: binding(ArtifactRole::Gauge),
        },
        dependencies,
    }
}

async fn observe_worker_pool(
    worker: &Worker,
    body: &BodyId,
    look: &LookSlug,
) -> (
    Vec<looklab_worker::pool::LookPool>,
    looklab_worker::pool::EvidenceObservation,
    Vec<looklab_schema::DependencyGeneration>,
    looklab_schema::BodyRealizationId,
) {
    let pools = looklab_worker::pool::build_all(
        worker.pool(),
        worker.config(),
        body,
        look,
        &looklab_worker::pool::EvidenceScope::Experimental,
    )
    .await
    .expect("pools");
    let realization = pools.first().expect("pool").realization.clone();
    let observation = looklab_worker::pool::EvidenceObservation::merge(
        pools.iter().map(|pool| &pool.observation),
    )
    .expect("merge");
    let dependencies = observation.dependency_refs();
    let snapshot = observation.snapshot_for(&dependencies).expect("snapshot");
    (pools, observation, snapshot, realization)
}

#[tokio::test]
async fn observation_snapshot_fences_metadata_changes_and_survives_append_only_arrivals() {
    use looklab_schema::{
        BodyStateStage, DependencyKind, DependencyRef, DependencyTarget, InvalidationReason,
        ModelSubject,
    };
    use looklab_server::model_store;

    let fixture = fixture().await;
    let worker = &fixture.worker;
    let dataset = looklab_fit::synth::dataset(&SynthConfig {
        seed: 41,
        images: 3,
        samples_per_image: 200,
        ..SynthConfig::default()
    });
    let credential = add_credential(worker, "endorsed", 1.0).await;
    let (contribution, _) = add_contribution(worker, &credential, &dataset, &[0, 1, 2], 100).await;
    let (recipe, _) = add_contribution_with(
        worker,
        &credential,
        &dataset,
        &[0],
        101,
        ContributionKind::Library,
        ContributionIntent::Recipe,
        Some(LOOK),
        "[]",
    )
    .await;
    let body = BodyId::new(BODY).expect("body");
    let look = LookSlug::new(LOOK).expect("look");
    let admission = looklab_server::RootAdmissionId::new();
    sqlx::query(
        "INSERT INTO root_admissions
         (id, admitted_by, contribution_id, scope, reason, admitted_at)
         VALUES (?, ?, ?, ?, 'test', 100)",
    )
    .bind(admission.as_str())
    .bind(credential.as_str())
    .bind(contribution.as_str())
    .bind(format!(
        r#"{{"rules":[{{"body":"{BODY}","look":"{LOOK}"}}]}}"#
    ))
    .execute(worker.pool())
    .await
    .expect("root admission");

    let (pools, observation, snapshot, realization) =
        observe_worker_pool(worker, &body, &look).await;
    let native_stage = looklab_worker::pool::stage_dependencies(
        &pools,
        looklab_worker::pool::EvidenceStage::Native,
    );
    let published_stage = looklab_worker::pool::stage_dependencies(
        &pools,
        looklab_worker::pool::EvidenceStage::Published,
    );
    assert!(
        !native_stage.iter().any(|dependency| {
            dependency.kind == DependencyKind::Contribution
                && dependency.target.as_str() == recipe.as_str()
        }),
        "native stage must exclude recipe rows"
    );
    assert!(
        published_stage.iter().any(|dependency| {
            dependency.kind == DependencyKind::Contribution
                && dependency.target.as_str() == recipe.as_str()
        }),
        "published stage must include recipe rows"
    );
    observation
        .snapshot_for(&native_stage)
        .expect("native stage refs were observed");
    observation
        .snapshot_for(&published_stage)
        .expect("published stage refs were observed");
    let dependencies = observation.dependency_refs();
    for kind in [
        DependencyKind::RootAdmission,
        DependencyKind::Standing,
        DependencyKind::IdentityResolution,
        DependencyKind::RootWeighting,
    ] {
        assert!(
            dependencies
                .iter()
                .any(|dependency| dependency.kind == kind),
            "observation has no {kind:?} dependency"
        );
    }
    let subject = ModelSubject::BodyRealization { realization }.key();
    let mut conn = worker.pool().acquire().await.expect("connection");
    let version = model_store::reserve_body_state(&mut conn, &body, BodyStateStage::Native, 0)
        .await
        .expect("reservation");
    model_store::insert_body_state(
        &mut conn,
        &observation_body_state(&body, BodyStateStage::Native, version, dependencies.clone()),
        &snapshot,
        0,
    )
    .await
    .expect("observed evidence commits");

    let pending_before = model_store::pending_generation(&mut conn, &subject)
        .await
        .expect("pending");
    model_store::note_evidence_arrival(&mut conn, &subject, 1)
        .await
        .expect("arrival");
    let pending_after = model_store::pending_generation(&mut conn, &subject)
        .await
        .expect("pending");
    assert!(
        pending_after > pending_before,
        "arrival did not queue a successor"
    );
    let version = model_store::reserve_body_state(&mut conn, &body, BodyStateStage::Published, 1)
        .await
        .expect("reservation");
    model_store::insert_body_state(
        &mut conn,
        &observation_body_state(
            &body,
            BodyStateStage::Published,
            version,
            dependencies.clone(),
        ),
        &snapshot,
        1,
    )
    .await
    .expect("append-only arrival leaves the observation valid");
    let consumed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM model_pending_consumption WHERE subject_key = ?")
            .bind(subject.as_str())
            .fetch_one(&mut *conn)
            .await
            .expect("consumption");
    assert_eq!(consumed, 0, "successor was consumed by the old snapshot");

    let root_weighting = DependencyRef::required(
        DependencyKind::RootWeighting,
        DependencyTarget::root_weighting_global(),
    );
    model_store::invalidate(
        &mut conn,
        &root_weighting,
        InvalidationReason::RootWeightingChange,
        2,
    )
    .await
    .expect("invalidate root weighting");
    let late = model_store::observe_dependency_snapshot(&mut conn, &dependencies, 2)
        .await
        .expect("late registration");
    let observed = snapshot
        .iter()
        .find(|entry| entry.dependency == root_weighting)
        .expect("observed root weighting")
        .generation;
    let registered = late
        .iter()
        .find(|entry| entry.dependency == root_weighting)
        .expect("late root weighting")
        .generation;
    assert!(
        registered > observed,
        "late registration did not see the change"
    );
    let version = model_store::reserve_body_state(&mut conn, &body, BodyStateStage::Native, 2)
        .await
        .expect("reservation");
    let error = model_store::insert_body_state(
        &mut conn,
        &observation_body_state(&body, BodyStateStage::Native, version, dependencies.clone()),
        &snapshot,
        2,
    )
    .await
    .expect_err("root change must fence the old commit");
    assert!(matches!(
        error,
        model_store::StoreError::StaleDependency { .. }
    ));

    drop(conn);
    let (_pools, observation, snapshot, _) = observe_worker_pool(worker, &body, &look).await;
    let dependencies = observation.dependency_refs();
    let standing = dependencies
        .iter()
        .find(|dependency| dependency.kind == DependencyKind::Standing)
        .cloned()
        .expect("standing dependency");
    sqlx::query("UPDATE credentials SET tier = 'seeder' WHERE id = ?")
        .bind(credential.as_str())
        .execute(worker.pool())
        .await
        .expect("standing");
    let mut conn = worker.pool().acquire().await.expect("connection");
    model_store::invalidate(
        &mut conn,
        &standing,
        InvalidationReason::StandingReinterpretation,
        3,
    )
    .await
    .expect("invalidate standing");
    let version = model_store::reserve_body_state(&mut conn, &body, BodyStateStage::Native, 3)
        .await
        .expect("reservation");
    let error = model_store::insert_body_state(
        &mut conn,
        &observation_body_state(&body, BodyStateStage::Native, version, dependencies.clone()),
        &snapshot,
        3,
    )
    .await
    .expect_err("standing change must fence the old commit");
    assert!(matches!(
        error,
        model_store::StoreError::StaleDependency { .. }
    ));

    drop(conn);
    let (_pools, observation, snapshot, _) = observe_worker_pool(worker, &body, &look).await;
    let dependencies = observation.dependency_refs();
    let identity = dependencies
        .iter()
        .find(|dependency| dependency.kind == DependencyKind::IdentityResolution)
        .cloned()
        .expect("identity dependency");
    sqlx::query("UPDATE contributions SET serial_hmac = ? WHERE id = ?")
        .bind([7_u8; 32].to_vec())
        .bind(contribution.as_str())
        .execute(worker.pool())
        .await
        .expect("identity");
    let mut conn = worker.pool().acquire().await.expect("connection");
    model_store::invalidate(&mut conn, &identity, InvalidationReason::IdentityMerge, 4)
        .await
        .expect("invalidate identity");
    let version = model_store::reserve_body_state(&mut conn, &body, BodyStateStage::Native, 4)
        .await
        .expect("reservation");
    let error = model_store::insert_body_state(
        &mut conn,
        &observation_body_state(&body, BodyStateStage::Native, version, dependencies),
        &snapshot,
        4,
    )
    .await
    .expect_err("identity change must fence the old commit");
    assert!(matches!(
        error,
        model_store::StoreError::StaleDependency { .. }
    ));
}
