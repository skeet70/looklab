// SPDX-License-Identifier: AGPL-3.0-or-later

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use looklab_model::file::{
    BaseField, BaseReference, BaseStatus, CameraRendering, DeclaredEncoding, Gamut, LicenseRecord,
    LogTransfer, LutData, LutDefinition, LutEmulation, LutRecord, OutputEncoding,
};
use looklab_model::{Look, LookDocument, LookIdentity, LookKind, LookPin, WbPolicy};
use looklab_publish::{LookListing, LookPage, SiteIndex};
use looklab_schema::{
    Applicability, ArtifactBinding, ArtifactRole, BodyId, CandidateSafety, DependencyKind,
    DependencyRef, DependencyTarget, EligibilitySnapshotId, FamilyTargetId, InvalidationReason,
    LookId, ModelSubject, PendingGeneration, PublishedTargetId, SafetyCheck, Sha256Hex, SourceRef,
    TargetBasis, TargetEligibility, TargetEligibilityReason, TargetEligibilityStatus,
    TargetVersion,
};
use looklab_server::admin::{self, ManifestArtifact};
use looklab_server::model_store;
use looklab_trust::VersionId;
use looklab_upload::LookSlug;
use looklab_worker::clock::now_unix;
use looklab_worker::jobs::{self, JobKind, PublicationGeneration};
use looklab_worker::{JobPayload, Worker, WorkerConfig, WorkerError};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tempfile::TempDir;

const NATIVE: &str = "classic-chrome";
const MATCHING: &str = "classic-chrome-lut";
const OTHER: &str = "leica-lut";
const PREVIEW: &str = "preview-only";

/// Jobs one fixture queue may run before it must settle.
const DRAIN_JOBS: usize = 64;
const DRAIN_DEADLINE: Duration = Duration::from_secs(900);

struct Fixture {
    _dir: TempDir,
    pool: SqlitePool,
    blobs: PathBuf,
    data: PathBuf,
    root: PathBuf,
}

async fn fixture() -> Fixture {
    let dir = TempDir::new().expect("temp dir");
    let pool = looklab_server::open_database(&dir.path().join("looklab.sqlite3"))
        .await
        .expect("database");
    let blobs = dir.path().join("blobs");
    std::fs::create_dir_all(&blobs).expect("blob dir");
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data");
    let root = dir.path().to_owned();
    Fixture {
        _dir: dir,
        pool,
        blobs,
        data,
        root,
    }
}

impl Fixture {
    fn publish_root(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    async fn worker(&self, site: &Path) -> Worker {
        let mut config = WorkerConfig::new(self.root.join("looklab.sqlite3"), self.blobs.clone());
        config.data = self.data.clone();
        config.snapshot_dir = self.data.join("community");
        config.transforms = self.root.join("transforms");
        config.site = site.to_owned();
        Worker::open(config).await.expect("worker")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn lut_data() -> LutData {
    LutData::new(
        2,
        [0.0; 3],
        [1.0; 3],
        (0..24).map(|value| value as f64 / 23.0).collect(),
    )
    .expect("lut")
}

fn license() -> LicenseRecord {
    LicenseRecord {
        own_work: true,
        source_license: None,
        source_url: None,
        attribution: "a donor".to_owned(),
    }
}

fn lut_definition(name: &str, emulation: LutEmulation) -> LutDefinition {
    LutDefinition {
        name: name.to_owned(),
        license: license(),
        encoding: DeclaredEncoding::SceneReferred {
            transfer: LogTransfer::Flog2,
            gamut: Gamut::Fgamut,
        },
        declared_base: None,
        output: OutputEncoding::Srgb,
        lut: LutRecord {
            size: 2,
            domain_min: [0.0; 3],
            domain_max: [1.0; 3],
            values_ref: looklab_model::BinRef::new("bin:lut").expect("ref"),
        },
        emulates: Some(emulation),
        superseded_by: None,
        notes: Vec::new(),
    }
}

fn lut_document(slug: &str, emulation: LutEmulation) -> Vec<u8> {
    let definition = lut_definition(slug, emulation);
    let identity =
        LookIdentity::new(slug, "1.0.0", LookKind::LutDefined, WbPolicy::Adaptive).expect("id");
    LookDocument::from_composition(
        identity,
        definition,
        lut_data(),
        None,
        Look::colorimetric().clip,
    )
    .expect("document")
    .encode()
    .expect("encode")
}

fn preview_document(slug: &str) -> Vec<u8> {
    let mut definition = lut_definition(
        slug,
        LutEmulation::FilmStock {
            name: "Preview".to_owned(),
        },
    );
    definition.encoding = DeclaredEncoding::DisplayReferred {
        base: BaseReference::neutral_baseline(),
        status: BaseStatus::BaseIncomplete {
            missing: BaseField::FilmSimulation,
        },
    };
    let identity =
        LookIdentity::new(slug, "1.0.0", LookKind::LutDefined, WbPolicy::Adaptive).expect("id");
    LookDocument::from_composition(
        identity,
        definition,
        lut_data(),
        None,
        Look::colorimetric().clip,
    )
    .expect("document")
    .encode()
    .expect("encode")
}

fn native_document(maker: &str, name: &str) -> Vec<u8> {
    let identity =
        LookIdentity::new(NATIVE, "1.0.0", LookKind::NativeFamily, WbPolicy::Adaptive).expect("id");
    let mut document = LookDocument::from_look(identity, Look::colorimetric()).expect("document");
    document.file.rendering = Some(CameraRendering {
        maker: maker.to_owned(),
        name: name.to_owned(),
    });
    document.encode().expect("encode")
}

async fn add_look(fixture: &Fixture, slug: &str, bytes: &[u8]) {
    add_look_with(fixture, slug, bytes, &[]).await;
}

async fn add_look_with(
    fixture: &Fixture,
    slug: &str,
    bytes: &[u8],
    dependencies: &[looklab_schema::DependencyRef],
) {
    let sha256 = hex(&Sha256::digest(bytes));
    std::fs::write(fixture.blobs.join(&sha256), bytes).expect("blob");
    let version = VersionId::new(1);
    admin::write_version_manifest(
        &fixture.pool,
        &LookSlug::try_from(slug.to_owned()).expect("slug"),
        version,
        admin::VersionStatus::Published,
        &[ManifestArtifact {
            name: "look.looklab".to_owned(),
            sha256: sha256.clone(),
        }],
        &[],
    )
    .await
    .expect("manifest");

    let document = LookDocument::decode(bytes).expect("document");
    let kind = document.file.look.kind;
    let look = LookId::new(slug).expect("look");
    let now = now_unix();
    let mut conn = fixture.pool.acquire().await.expect("connection");
    match kind {
        LookKind::LutDefined => {
            let matchable = document.is_matchable();
            model_store::record_target_eligibility(
                &mut conn,
                &TargetEligibility {
                    id: EligibilitySnapshotId::from_digest([0; 32]),
                    target: PublishedTargetId {
                        look,
                        version: TargetVersion::new(version.get()).expect("version"),
                    },
                    basis: TargetBasis::LutComposition,
                    artifacts: vec![ArtifactBinding {
                        sha256: Sha256Hex::parse(&sha256).expect("digest"),
                        role: ArtifactRole::Look,
                    }],
                    base_pin: None,
                    support_uncertainty_source: None,
                    status: if matchable {
                        TargetEligibilityStatus::Eligible
                    } else {
                        TargetEligibilityStatus::Ineligible
                    },
                    reasons: if matchable {
                        Vec::new()
                    } else {
                        vec![TargetEligibilityReason::LutImportInvalid]
                    },
                    dependencies: dependencies.to_vec(),
                },
                now,
            )
            .await
            .expect("eligibility");
        }
        LookKind::NativeFamily => {
            let subject = model_store::register_subject(
                &mut conn,
                &ModelSubject::SharedFamily { family: look },
                now,
            )
            .await
            .expect("subject");
            model_store::record_subject_revision(
                &mut conn,
                &subject,
                version.get(),
                model_store::SubjectRevisionRole::Target,
                None,
                None,
                now,
            )
            .await
            .expect("target revision");
        }
    }
}

async fn publish(fixture: &Fixture, name: &str) -> (SiteIndex, PathBuf) {
    let out = fixture.publish_root(name).join("data");
    std::fs::create_dir_all(out.parent().expect("root")).expect("site root");
    let config = looklab_worker::publish::PublishConfig {
        db: fixture.root.join("unused.sqlite3"),
        blobs: fixture.blobs.clone(),
        data: fixture.data.clone(),
        manuals: fixture.data.join("manuals"),
        snapshot_dir: fixture.data.join("community"),
        transforms: fixture.root.join("transforms"),
        out: out.clone(),
    };
    looklab_worker::publish::publish_with_pool(&fixture.pool, &config)
        .await
        .expect("publish");
    let index: SiteIndex =
        serde_json::from_slice(&std::fs::read(out.join("data/index.json")).expect("index"))
            .expect("index json");
    (index, out)
}

fn page(out: &Path, slug: &str) -> Option<LookPage> {
    let path = out.join(format!("data/looks/{slug}.json"));
    std::fs::read(path)
        .ok()
        .map(|bytes| serde_json::from_slice(&bytes).expect("page json"))
}

#[tokio::test]
async fn publishing_a_matching_native_look_supersedes_the_lut_and_a_moderator_can_hide_and_relist()
{
    let fixture = fixture().await;
    add_look(
        &fixture,
        NATIVE,
        &native_document("Fujifilm", "Classic Chrome"),
    )
    .await;
    add_look(
        &fixture,
        MATCHING,
        &lut_document(
            MATCHING,
            LutEmulation::CameraRendering {
                maker: "fujifilm".to_owned(),
                rendering: "classic chrome".to_owned(),
            },
        ),
    )
    .await;
    add_look(
        &fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::CameraRendering {
                maker: "leica".to_owned(),
                rendering: "classic".to_owned(),
            },
        ),
    )
    .await;
    add_look(&fixture, PREVIEW, &preview_document(PREVIEW)).await;

    let (index, out) = publish(&fixture, "site").await;
    assert!(
        index
            .looks
            .iter()
            .any(|look| look.slug.as_str() == MATCHING)
    );
    let matching_summary = index
        .looks
        .iter()
        .find(|look| look.slug.as_str() == MATCHING)
        .expect("matching summary");
    assert!(matching_summary.latest().expect("version").matchable);
    let preview_summary = index
        .looks
        .iter()
        .find(|look| look.slug.as_str() == PREVIEW)
        .expect("preview summary");
    let preview_version = preview_summary.latest().expect("version");
    assert!(!preview_version.matchable);
    assert!(!preview_version.card_eligible);
    assert_eq!(
        preview_version.eligibility_status,
        Some(TargetEligibilityStatus::Ineligible)
    );
    assert!(preview_summary.selected.is_none());
    let superseded = page(&out, MATCHING).expect("lut page");
    assert_eq!(superseded.listing, LookListing::Listed);
    assert_eq!(
        superseded.superseded_by,
        Some(LookPin::new(NATIVE, "1.0.0").expect("pin"))
    );
    let preview = page(&out, PREVIEW).expect("preview page");
    assert_eq!(preview.listing, LookListing::Listed);
    assert!(!preview.versions[0].matchable);
    assert!(
        out.join(format!("data/looks/{MATCHING}/1.0.0/look.looklab"))
            .exists()
    );
    let other = page(&out, OTHER).expect("other page");
    assert_eq!(other.superseded_by, None);
    let written: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM look_listings WHERE look = ?")
        .bind(OTHER)
        .fetch_one(&fixture.pool)
        .await
        .expect("listing row");
    assert_eq!(written, 0);

    let moderator = credential(&fixture.pool).await;
    admin::hide_look(
        &fixture.pool,
        &moderator,
        &LookSlug::try_from(MATCHING).expect("slug"),
        "superseded by a native Look",
    )
    .await
    .expect("hide");
    let hidden: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE type = 'look_hidden'")
            .fetch_one(&fixture.pool)
            .await
            .expect("audit rows");
    assert_eq!(hidden, 1);

    let (index, out) = publish(&fixture, "site").await;
    assert!(
        !index
            .looks
            .iter()
            .any(|look| look.slug.as_str() == MATCHING)
    );
    assert!(page(&out, MATCHING).is_none());
    assert!(
        !out.join(format!("data/looks/{MATCHING}/1.0.0/look.looklab"))
            .exists()
    );
    let log: looklab_publish::AuditLog =
        serde_json::from_slice(&std::fs::read(out.join("data/audit-log.json")).expect("log"))
            .expect("log json");
    assert!(log.entries.iter().any(|entry| matches!(
        &entry.event,
        looklab_publish::AuditEvent::LookListing {
            state: LookListing::Hidden,
            ..
        }
    )));

    admin::relist_look(
        &fixture.pool,
        &moderator,
        &LookSlug::try_from(MATCHING).expect("slug"),
        "the native Look is withdrawn",
    )
    .await
    .expect("relist");
    let (index, out) = publish(&fixture, "site").await;
    assert!(
        index
            .looks
            .iter()
            .any(|look| look.slug.as_str() == MATCHING)
    );
    assert_eq!(
        page(&out, MATCHING).expect("lut page").superseded_by,
        Some(LookPin::new(NATIVE, "1.0.0").expect("pin"))
    );
}

fn read_index(out: &Path) -> SiteIndex {
    serde_json::from_slice(&std::fs::read(out.join("data/index.json")).expect("index"))
        .expect("index json")
}

/// A manifest write queues a LUT rebase job; publication tests settle it first.
async fn drain_manifest_jobs(worker: &Worker) {
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("manifest jobs");
}

/// Claims the queued publisher before it takes its snapshot and writes.
async fn pause_publisher(worker: &Worker) -> (jobs::JobId, i64, PublicationGeneration) {
    jobs::request_publish(worker.pool(), 0)
        .await
        .expect("publication request");
    let observed = jobs::publication_generation(worker.pool())
        .await
        .expect("generation");
    let job = jobs::claim(worker.pool(), 3_600, now_unix(), jobs::Lane::All)
        .await
        .expect("claim")
        .expect("queued publisher");
    assert_eq!(job.kind, JobKind::PublishSite);
    (job.id, job.attempts, observed)
}

#[tokio::test]
async fn a_running_publisher_blocks_another_publish_claim() {
    let fixture = fixture().await;
    add_look(
        &fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::CameraRendering {
                maker: "leica".to_owned(),
                rendering: "classic".to_owned(),
            },
        ),
    )
    .await;
    let site = fixture.publish_root("drain");
    std::fs::create_dir_all(&site).expect("site root");
    let worker = fixture.worker(&site.join("data")).await;
    drain_manifest_jobs(&worker).await;

    let (job, attempts, observed) = pause_publisher(&worker).await;
    worker
        .enqueue(&JobPayload::PublishSite, 0)
        .await
        .expect("second publisher");
    assert!(
        jobs::claim(worker.pool(), 3_600, now_unix(), jobs::Lane::All)
            .await
            .expect("claim")
            .is_none(),
        "the running publisher holds the output"
    );

    assert!(
        jobs::complete_publish(worker.pool(), &job, attempts, observed, now_unix())
            .await
            .expect("complete")
    );
    let next = jobs::claim(worker.pool(), 3_600, now_unix(), jobs::Lane::All)
        .await
        .expect("claim")
        .expect("publish job");
    assert_eq!(next.kind, JobKind::PublishSite);
}

#[tokio::test]
async fn a_superseded_claim_cannot_overwrite_a_newer_publisher() {
    let fixture = fixture().await;
    add_look(
        &fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::CameraRendering {
                maker: "leica".to_owned(),
                rendering: "classic".to_owned(),
            },
        ),
    )
    .await;
    let site = fixture.publish_root("drain");
    std::fs::create_dir_all(&site).expect("site root");
    let out = site.join("data");
    let worker = fixture.worker(&out).await;
    drain_manifest_jobs(&worker).await;
    let moderator = credential(worker.pool()).await;
    let slug = LookSlug::try_from(OTHER.to_owned()).expect("slug");

    jobs::request_publish(worker.pool(), 0)
        .await
        .expect("publication request");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("initial publication");
    assert!(page(&out, OTHER).is_some());

    let (stale_job, stale_attempts, _observed) = pause_publisher(&worker).await;
    let stale = jobs::JobOwnership {
        id: stale_job.clone(),
        attempts: stale_attempts,
    };

    sqlx::query("UPDATE jobs SET locked_until = 0 WHERE id = ?")
        .bind(stale_job.as_str())
        .execute(worker.pool())
        .await
        .expect("expire lease");
    admin::hide_look(
        worker.pool(),
        &moderator,
        &slug,
        "the donor asked for removal",
    )
    .await
    .expect("hide");
    assert_eq!(
        worker
            .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
            .await
            .expect("second publisher"),
        1
    );
    assert!(
        !read_index(&out)
            .looks
            .iter()
            .any(|look| look.slug.as_str() == OTHER)
    );
    assert!(page(&out, OTHER).is_none());

    admin::relist_look(
        worker.pool(),
        &moderator,
        &slug,
        "the donor changed their mind",
    )
    .await
    .expect("relist");
    let error = worker
        .publish_owned(&stale)
        .await
        .expect_err("superseded claim");
    assert!(matches!(error, WorkerError::Job(_)), "{error}");
    assert!(
        !read_index(&out)
            .looks
            .iter()
            .any(|look| look.slug.as_str() == OTHER)
    );
    assert!(page(&out, OTHER).is_none());
}

#[tokio::test]
async fn a_second_publisher_waits_for_the_output_lock() {
    let fixture = fixture().await;
    add_look(
        &fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::CameraRendering {
                maker: "leica".to_owned(),
                rendering: "classic".to_owned(),
            },
        ),
    )
    .await;
    let (index, out) = publish(&fixture, "site").await;
    assert!(index.looks.iter().any(|look| look.slug.as_str() == OTHER));
    let moderator = credential(&fixture.pool).await;
    admin::hide_look(
        &fixture.pool,
        &moderator,
        &LookSlug::try_from(OTHER.to_owned()).expect("slug"),
        "a rights claim",
    )
    .await
    .expect("hide");

    let config = looklab_worker::publish::PublishConfig {
        db: fixture.root.join("looklab.sqlite3"),
        blobs: fixture.blobs.clone(),
        data: fixture.data.clone(),
        manuals: fixture.data.join("manuals"),
        snapshot_dir: fixture.data.join("community"),
        transforms: fixture.root.join("transforms"),
        out: out.clone(),
    };
    let held = config.lock_output().expect("output lock");
    let publisher_config = config.clone();
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let publisher = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        started_tx.send(()).expect("started");
        let published = runtime.block_on(looklab_worker::publish_site(&publisher_config));
        done_tx.send(published.is_ok()).expect("done");
    });

    started_rx.recv().expect("started");
    assert!(
        matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "published while another publisher held the output lock"
    );
    drop(held);
    assert!(
        done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("second publisher")
    );
    publisher.join().expect("publisher");
    assert!(
        !read_index(&out)
            .looks
            .iter()
            .any(|look| look.slug.as_str() == OTHER)
    );
    assert!(page(&out, OTHER).is_none());
}

#[tokio::test(flavor = "current_thread")]
async fn a_waiting_publisher_leaves_the_current_thread_runtime_free() {
    let fixture = fixture().await;
    add_look(
        &fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::CameraRendering {
                maker: "leica".to_owned(),
                rendering: "classic".to_owned(),
            },
        ),
    )
    .await;
    let (index, out) = publish(&fixture, "site").await;
    assert!(index.looks.iter().any(|look| look.slug.as_str() == OTHER));
    let moderator = credential(&fixture.pool).await;
    admin::hide_look(
        &fixture.pool,
        &moderator,
        &LookSlug::try_from(OTHER.to_owned()).expect("slug"),
        "a rights claim",
    )
    .await
    .expect("hide");

    let config = looklab_worker::publish::PublishConfig {
        db: fixture.root.join("unused.sqlite3"),
        blobs: fixture.blobs.clone(),
        data: fixture.data.clone(),
        manuals: fixture.data.join("manuals"),
        snapshot_dir: fixture.data.join("community"),
        transforms: fixture.root.join("transforms"),
        out: out.clone(),
    };
    let held = config.lock_output().expect("output lock");
    let (progress_tx, progress_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let publish_config = config.clone();
    let pool = fixture.pool.clone();
    let runtime_thread = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let outcome = runtime.block_on(async move {
            let mut publishing = Box::pin(looklab_worker::publish::publish_with_pool(
                &pool,
                &publish_config,
            ));
            let (signal_tx, signal_rx) = tokio::sync::oneshot::channel();
            tokio::spawn(async move {
                let _ = signal_tx.send(());
            });
            tokio::select! {
                biased;
                result = &mut publishing => {
                    return Err(format!("published while the output lock was held: {result:?}"));
                }
                _ = signal_rx => {}
            }
            let _ = progress_tx.send(());
            publishing
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        done_tx.send(outcome).expect("done");
    });

    let progressed = progress_rx.recv_timeout(Duration::from_secs(10)).is_ok();
    drop(held);
    let outcome = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("publisher finished");
    runtime_thread.join().expect("runtime thread");
    assert!(
        progressed,
        "the current-thread runtime made no progress while the publisher waited"
    );
    outcome.expect("publish after the lock");
    assert!(
        !read_index(&out)
            .looks
            .iter()
            .any(|look| look.slug.as_str() == OTHER)
    );
    assert!(page(&out, OTHER).is_none());
}

#[tokio::test]
async fn a_permanent_publication_failure_waits_for_a_new_request() {
    let fixture = fixture().await;
    let document = lut_document(
        OTHER,
        LutEmulation::CameraRendering {
            maker: "leica".to_owned(),
            rendering: "classic".to_owned(),
        },
    );
    add_look(&fixture, OTHER, &document).await;
    let site = fixture.publish_root("drain");
    std::fs::create_dir_all(&site).expect("site root");
    let out = site.join("data");
    let worker = fixture.worker(&out).await;
    drain_manifest_jobs(&worker).await;
    let startup_pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM jobs
         WHERE kind = 'publish_site' AND status IN ('queued', 'running')",
    )
    .fetch_one(worker.pool())
    .await
    .expect("startup publishers");
    assert_eq!(
        startup_pending, 0,
        "startup assessment and publication work must settle first"
    );

    let blob = fixture.blobs.join(hex(&Sha256::digest(&document)));
    std::fs::write(&blob, b"corrupt").expect("corrupt blob");

    jobs::request_publish(worker.pool(), 0)
        .await
        .expect("publication request");
    let error = worker.run_once().await.expect_err("hash mismatch");
    assert!(matches!(error, WorkerError::Data(_)), "{error}");

    for _ in 0..5 {
        assert!(worker.run_once().await.expect("idle").is_none());
    }
    let (failed, pending): (i64, i64) = sqlx::query_as(
        "SELECT
           COALESCE(SUM(CASE WHEN status = 'failed' THEN 1 ELSE 0 END), 0),
           COALESCE(SUM(CASE WHEN status IN ('queued', 'running') THEN 1 ELSE 0 END), 0)
         FROM jobs WHERE kind = 'publish_site'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("publisher jobs");
    assert_eq!(
        failed, 1,
        "a terminal failure must record one failed publisher"
    );
    assert_eq!(
        pending, 0,
        "a terminal failure must not spawn replacement publishers"
    );
    let (status, attempts): (String, i64) = sqlx::query_as(
        "SELECT status, attempts FROM jobs
         WHERE kind = 'publish_site' AND status = 'failed'",
    )
    .fetch_one(worker.pool())
    .await
    .expect("failed publisher");
    assert_eq!((status.as_str(), attempts), ("failed", 1));

    std::fs::write(&blob, &document).expect("repair blob");
    jobs::request_publish(worker.pool(), 0)
        .await
        .expect("repair request");
    assert_eq!(
        worker
            .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
            .await
            .expect("repaired publication"),
        1
    );
    assert!(page(&out, OTHER).is_some());
    assert!(
        read_index(&out)
            .looks
            .iter()
            .any(|look| look.slug.as_str() == OTHER)
    );
}

#[tokio::test]
async fn a_hide_during_publication_reaches_the_site_without_another_request() {
    let fixture = fixture().await;
    add_look(
        &fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::CameraRendering {
                maker: "leica".to_owned(),
                rendering: "classic".to_owned(),
            },
        ),
    )
    .await;
    let site = fixture.publish_root("drain");
    std::fs::create_dir_all(&site).expect("site root");
    let out = site.join("data");
    let worker = fixture.worker(&out).await;
    drain_manifest_jobs(&worker).await;
    let moderator = credential(worker.pool()).await;
    let slug = LookSlug::try_from(OTHER.to_owned()).expect("slug");

    jobs::request_publish(worker.pool(), 0)
        .await
        .expect("publication request");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("initial publication");
    assert!(page(&out, OTHER).is_some());

    let (job, attempts, observed) = pause_publisher(&worker).await;

    admin::hide_look(
        worker.pool(),
        &moderator,
        &slug,
        "the donor asked for removal",
    )
    .await
    .expect("hide");
    assert!(
        worker.run_once().await.expect("claim").is_none(),
        "a publisher is already running"
    );
    assert!(page(&out, OTHER).is_some());

    assert!(
        jobs::complete_publish(worker.pool(), &job, attempts, observed, now_unix())
            .await
            .expect("complete")
    );
    assert_eq!(
        worker
            .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
            .await
            .expect("successor"),
        1
    );

    let index = read_index(&out);
    assert!(!index.looks.iter().any(|look| look.slug.as_str() == OTHER));
    assert!(page(&out, OTHER).is_none());
    assert!(!out.join(format!("data/looks/{OTHER}")).exists());
}

#[tokio::test]
async fn a_relist_during_publication_restores_the_site_without_another_request() {
    let fixture = fixture().await;
    add_look(
        &fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::CameraRendering {
                maker: "leica".to_owned(),
                rendering: "classic".to_owned(),
            },
        ),
    )
    .await;
    let site = fixture.publish_root("drain");
    std::fs::create_dir_all(&site).expect("site root");
    let out = site.join("data");
    let worker = fixture.worker(&out).await;
    drain_manifest_jobs(&worker).await;
    let moderator = credential(worker.pool()).await;
    let slug = LookSlug::try_from(OTHER.to_owned()).expect("slug");

    admin::hide_look(worker.pool(), &moderator, &slug, "a rights claim")
        .await
        .expect("hide");
    worker
        .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
        .await
        .expect("initial publication");
    assert!(page(&out, OTHER).is_none());

    let (job, attempts, observed) = pause_publisher(&worker).await;

    admin::relist_look(worker.pool(), &moderator, &slug, "the claim was withdrawn")
        .await
        .expect("relist");
    assert!(
        worker.run_once().await.expect("claim").is_none(),
        "a publisher is already running"
    );
    assert!(page(&out, OTHER).is_none());

    assert!(
        jobs::complete_publish(worker.pool(), &job, attempts, observed, now_unix())
            .await
            .expect("complete")
    );
    assert_eq!(
        worker
            .run_until_idle_bounded(DRAIN_JOBS, DRAIN_DEADLINE)
            .await
            .expect("successor"),
        1
    );

    let index = read_index(&out);
    assert!(index.looks.iter().any(|look| look.slug.as_str() == OTHER));
    assert_eq!(
        page(&out, OTHER).expect("restored page").listing,
        LookListing::Listed
    );
    assert!(
        out.join(format!("data/looks/{OTHER}/1.0.0/look.looklab"))
            .exists()
    );
}

async fn credential(db: &SqlitePool) -> looklab_server::CredentialId {
    let id = looklab_server::CredentialId::new();
    sqlx::query(
        "INSERT INTO credentials
         (id, credential_id, webauthn_credential, tier, roles, reputation, created_at, status)
         VALUES (?, ?, '{}', 'new', '[\"moderator\"]', 0.5, 0, 'active')",
    )
    .bind(id.as_str())
    .bind(id.as_str().as_bytes())
    .execute(db)
    .await
    .expect("credential");
    id
}

#[tokio::test]
async fn a_matchable_lut_without_eligibility_is_not_listed_as_a_target() {
    let fixture = fixture().await;
    let bytes = lut_document(
        OTHER,
        LutEmulation::FilmStock {
            name: "Synthetic film".to_owned(),
        },
    );
    assert!(
        LookDocument::decode(&bytes)
            .expect("document")
            .is_matchable()
    );
    let sha256 = hex(&Sha256::digest(&bytes));
    std::fs::write(fixture.blobs.join(&sha256), &bytes).expect("blob");
    admin::write_version_manifest(
        &fixture.pool,
        &LookSlug::try_from(OTHER.to_owned()).expect("slug"),
        VersionId::new(1),
        admin::VersionStatus::Published,
        &[ManifestArtifact {
            name: "look.looklab".to_owned(),
            sha256,
        }],
        &[],
    )
    .await
    .expect("manifest");
    let (index, out) = publish(&fixture, "unassessed-target").await;
    assert!(!index.looks.iter().any(|look| look.slug.as_str() == OTHER));
    assert!(page(&out, OTHER).is_none());
}

#[tokio::test]
async fn a_source_change_keeps_published_versions_downloadable_and_queues_a_refit() {
    let fixture = fixture().await;
    let previous = model_store::NumericalSources {
        fitter: SourceRef::new("looklab-fit@previous").expect("fitter"),
        evaluator: SourceRef::new("looklab-evaluator@previous").expect("evaluator"),
        model: SourceRef::new("looklab-model@previous").expect("model"),
    };
    model_store::sync_active_numerical_sources_fenced(&fixture.pool, &previous, 0)
        .await
        .expect("previous sources");
    add_dependent_looks(&fixture, &previous, &previous.dependencies()).await;

    let site = fixture.publish_root("site");
    let worker = fixture.worker(&site).await;

    let (index, out) = publish(&fixture, "after-source-change").await;
    assert_served(&index, &out);
    assert!(
        refit_queued(&fixture, &worker).await,
        "the family needs a refit under the new sources"
    );
}

#[tokio::test]
async fn a_schema_reinterpretation_keeps_published_versions_downloadable_and_queues_a_refit() {
    let fixture = fixture().await;
    let body = looklab_schema::BodyId::new("fujifilm/x-t4").expect("body");
    let schema =
        DependencyRef::required(DependencyKind::Schema, DependencyTarget::schema(&body, 1));
    add_dependent_looks(
        &fixture,
        &looklab_worker::source_identity::sources().storage(),
        std::slice::from_ref(&schema),
    )
    .await;
    let site = fixture.publish_root("site");
    let worker = fixture.worker(&site).await;
    {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        model_store::invalidate_schema_versions(
            &mut conn,
            &body,
            &[],
            InvalidationReason::SchemaReinterpretation,
            now_unix(),
        )
        .await
        .expect("schema reinterpretation");
        assert!(
            matches!(
                model_store::dependency_snapshot(&mut conn, std::slice::from_ref(&schema)).await,
                Err(model_store::StoreError::RevokedDependency { .. })
            ),
            "new work must not observe the reinterpreted schema version"
        );
    }

    let (index, out) = publish(&fixture, "after-schema-change").await;
    assert_served(&index, &out);
    assert!(
        refit_queued(&fixture, &worker).await,
        "the family needs a refit under the new schema"
    );
}

#[tokio::test]
async fn a_contribution_withdrawal_still_withdraws_dependent_versions() {
    let fixture = fixture().await;
    let contribution = DependencyRef::required(
        DependencyKind::Contribution,
        DependencyTarget::contribution(
            &looklab_schema::ContributionRef::new("contribution-a").expect("contribution"),
        ),
    );
    add_dependent_looks(
        &fixture,
        &looklab_worker::source_identity::sources().storage(),
        std::slice::from_ref(&contribution),
    )
    .await;
    {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        model_store::invalidate(
            &mut conn,
            &contribution,
            InvalidationReason::Withdrawal,
            now_unix(),
        )
        .await
        .expect("withdrawal");
    }

    let (index, _) = publish(&fixture, "after-withdrawal").await;
    for slug in [OTHER, NATIVE] {
        let latest = index
            .looks
            .iter()
            .find(|look| look.slug.as_str() == slug)
            .and_then(|look| look.latest())
            .expect("listed version");
        assert!(
            matches!(latest.applicability, Applicability::Invalidated { .. }),
            "{slug}"
        );
        assert!(!latest.permits_new_outputs(), "{slug}");
    }
}

/// Publishes a matchable LUT and a seeded native family whose eligibility and head require
/// `dependencies`.
async fn add_dependent_looks(
    fixture: &Fixture,
    sources: &model_store::NumericalSources,
    dependencies: &[DependencyRef],
) {
    {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        model_store::observe_dependency_snapshot(&mut conn, dependencies, 0)
            .await
            .expect("registered dependencies");
    }
    add_look_with(
        fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::FilmStock {
                name: "Synthetic film".to_owned(),
            },
        ),
        dependencies,
    )
    .await;
    add_look(
        fixture,
        NATIVE,
        &native_document("Fujifilm", "Classic Chrome"),
    )
    .await;
    let family = LookId::new(NATIVE).expect("family");
    let target = FamilyTargetId {
        family: family.clone(),
        version: TargetVersion::new(1).expect("version"),
    };
    let job = looklab_server::JobId::new();
    sqlx::query(
        "INSERT INTO jobs (id, kind, payload, status, attempts, run_after, created_at)
         VALUES (?, 'refit', '{}', 'running', 1, 0, 0)",
    )
    .bind(job.as_str())
    .execute(&fixture.pool)
    .await
    .expect("job");
    {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        let snapshot = model_store::dependency_snapshot(&mut conn, dependencies)
            .await
            .expect("snapshot");
        let seeded = model_store::seed_family_target(
            &mut conn,
            &model_store::FamilySeed {
                family: &family,
                sources,
                expected_anchor: None,
                target: &target,
                safety: CandidateSafety {
                    numerical: SafetyCheck::Passed,
                    release_gates: SafetyCheck::Passed,
                },
                source_limited: true,
                seed_bodies: &[BodyId::new("fujifilm/x-t5").expect("body")],
                dependencies,
                lease: model_store::JobLease {
                    job: &job,
                    attempts: 1,
                },
                snapshot: &snapshot,
                observed_pending: PendingGeneration::new(0),
            },
            0,
        )
        .await
        .expect("seed");
        assert_eq!(seeded, model_store::FamilySelectionOutcome::Selected);
        model_store::record_target_eligibility(
            &mut conn,
            &TargetEligibility {
                id: EligibilitySnapshotId::from_digest([0; 32]),
                target: PublishedTargetId::from(&target),
                basis: TargetBasis::NativeFamily,
                artifacts: Vec::new(),
                base_pin: None,
                support_uncertainty_source: None,
                status: TargetEligibilityStatus::Eligible,
                reasons: Vec::new(),
                dependencies: dependencies.to_vec(),
            },
            0,
        )
        .await
        .expect("eligibility");
    }
    sqlx::query("DELETE FROM jobs WHERE id = ?")
        .bind(job.as_str())
        .execute(&fixture.pool)
        .await
        .expect("settled job");
}

/// Both looks from [`add_dependent_looks`] stay current, downloadable and matchable.
fn assert_served(index: &SiteIndex, out: &Path) {
    for slug in [OTHER, NATIVE] {
        let summary = index
            .looks
            .iter()
            .find(|look| look.slug.as_str() == slug)
            .expect("listed look");
        let latest = summary.latest().expect("version");
        assert_eq!(latest.applicability, Applicability::Current, "{slug}");
        assert!(latest.permits_new_outputs(), "{slug}");
        let page = page(out, slug).expect("look page");
        assert_eq!(page.versions[0].applicability, Applicability::Current);
        assert!(
            out.join(format!("data/looks/{slug}/1.0.0/look.looklab"))
                .exists()
        );
    }
    let lut = index
        .looks
        .iter()
        .find(|look| look.slug.as_str() == OTHER)
        .and_then(|look| look.latest())
        .expect("lut version");
    assert!(lut.matchable);
    assert_eq!(
        lut.eligibility_status,
        Some(TargetEligibilityStatus::Eligible)
    );
    let head = index
        .looks
        .iter()
        .find(|look| look.slug.as_str() == NATIVE)
        .and_then(|look| look.head.as_ref())
        .expect("family head");
    assert_eq!(head.applicability, Applicability::Current);
}

async fn refit_queued(fixture: &Fixture, worker: &Worker) -> bool {
    looklab_worker::model_fit::enqueue_pending(
        worker.pool(),
        &WorkerConfig::new(fixture.root.join("looklab.sqlite3"), fixture.blobs.clone()),
        now_unix(),
    )
    .await
    .expect("pending refit")
    .is_some()
}

#[tokio::test]
async fn revert_and_intake_block_rows_reach_the_public_audit_log() {
    let fixture = fixture().await;
    add_look(
        &fixture,
        OTHER,
        &lut_document(
            OTHER,
            LutEmulation::FilmStock {
                name: "Synthetic film".to_owned(),
            },
        ),
    )
    .await;
    let rows = [
        (
            "revert",
            serde_json::json!({
                "event": "revert",
                "actor": "cli",
                "look": "reverted-look",
                "reason": "the source LUT was mislabelled",
                "plan": {
                    "target_version": 2,
                    "rejected_contributions": ["contribution-a", "contribution-b"],
                    "restoration": {"historical_needs_rebuild": {"reason": "dependency_invalidated"}},
                },
            }),
        ),
        (
            "credential_intake_blocked",
            serde_json::json!({
                "event": "credential_intake_blocked",
                "actor": "cli",
                "subject": "blocked-credential",
                "reason": "repeated mislabelled uploads",
            }),
        ),
        (
            "credential_evidence_moderated",
            serde_json::json!({
                "event": "credential_evidence_moderated",
                "actor": "cli",
                "subject": "excluded-credential",
                "action": "restore",
                "reason": "evidence verified",
            }),
        ),
    ];
    for (kind, payload) in rows {
        sqlx::query("INSERT INTO audit_log (type, payload, ts) VALUES (?, ?, 0)")
            .bind(kind)
            .bind(payload.to_string())
            .execute(&fixture.pool)
            .await
            .expect("audit row");
    }
    let (_, out) = publish(&fixture, "audit-events").await;
    let log: looklab_publish::AuditLog =
        serde_json::from_slice(&std::fs::read(out.join("data/audit-log.json")).expect("log"))
            .expect("log json");

    let revert = log
        .entries
        .iter()
        .find_map(|entry| match &entry.event {
            looklab_publish::AuditEvent::Revert {
                look,
                to_version,
                rejected,
                held,
                reason,
                ..
            } => Some((look, to_version, rejected, held, reason)),
            _ => None,
        })
        .expect("published revert");
    assert_eq!(revert.0.as_str(), "reverted-look");
    assert_eq!(revert.1.as_str(), "2");
    assert_eq!(
        revert
            .2
            .iter()
            .map(looklab_publish::ContributionRef::as_str)
            .collect::<Vec<_>>(),
        ["contribution-a", "contribution-b"]
    );
    assert!(*revert.3);
    assert_eq!(revert.4, "the source LUT was mislabelled");

    let block = log
        .entries
        .iter()
        .find_map(|entry| match &entry.event {
            looklab_publish::AuditEvent::CredentialIntakeBlocked {
                moderator,
                subject,
                reason,
            } => Some((moderator, subject, reason)),
            _ => None,
        })
        .expect("published intake block");
    assert_eq!(block.0.as_str(), "cli");
    assert_eq!(block.1.as_str(), "blocked-credential");
    assert_eq!(block.2, "repeated mislabelled uploads");

    assert!(log.entries.iter().any(|entry| {
        matches!(
            &entry.event,
            looklab_publish::AuditEvent::CredentialEvidenceModerated {
                moderator,
                subject,
                action: looklab_publish::CredentialEvidenceAction::Restore,
                reason,
            } if moderator.as_str() == "cli"
                && subject.as_str() == "excluded-credential"
                && reason == "evidence verified"
        )
    }));
}
