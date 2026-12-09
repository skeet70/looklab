// SPDX-License-Identifier: AGPL-3.0-or-later

use std::time::Duration;

use sqlx::SqlitePool;
use tracing::Instrument as _;

use crate::clock::now_unix;
use crate::config::WorkerConfig;
use crate::db;
use crate::error::{Result, WorkerError};
use crate::jobs::{self, ClaimedJob, JobId, JobKind, JobPayload};
use crate::publish::{self, PublishConfig, PublishSummary};
use crate::refit::{self, RefitOutcome};
use crate::{bounties, cards, consistency, duplicates, gc, lut_import, lut_rebase};

const BLOB_GC_INTERVAL_SECONDS: i64 = 3_600;

pub struct Worker {
    pool: SqlitePool,
    config: WorkerConfig,
}

impl Worker {
    pub async fn open(config: WorkerConfig) -> Result<Self> {
        if config.native_endpoint.is_some() && config.lane != jobs::Lane::Fit {
            return Err(WorkerError::Data(
                "native endpoint certification requires the fit lane".to_owned(),
            ));
        }
        std::fs::create_dir_all(&config.blobs)?;
        let pool = looklab_server::open_database(&config.db).await?;
        let activation = crate::source_identity::activate(&pool).await?;
        looklab_server::root_context::activate_transition(&pool, activation.generation).await?;
        if config.lane.includes(&JobKind::ModelAssessment) {
            crate::model_assessment::enqueue_engine_verification(&pool, &config, now_unix())
                .await?;
        }
        if config.native_endpoint.is_none() && config.lane.includes(&JobKind::ConsistencyScore) {
            consistency::enqueue_unscored_selections(&pool, &config, now_unix()).await?;
        }
        Ok(Self { pool, config })
    }

    pub fn config(&self) -> &WorkerConfig {
        &self.config
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    pub async fn enqueue(&self, payload: &JobPayload, run_after: i64) -> Result<JobId> {
        jobs::enqueue(&self.pool, payload, run_after).await
    }

    /// Fails without touching the site when `ownership` has moved on.
    pub async fn publish_owned(&self, ownership: &jobs::JobOwnership) -> Result<PublishSummary> {
        let config = PublishConfig::from_worker(&self.config);
        let lock = config.lock_output_async().await?;
        // The lock precedes the check so a claim that waited behind a newer publisher writes nothing.
        ownership.check(&self.pool).await?;
        publish::publish_with_pool_locked(&self.pool, &config, &lock).await
    }

    /// A failed job is marked before the error returns.
    pub async fn run_once(&self) -> Result<Option<JobId>> {
        let now = now_unix();
        if self.config.native_endpoint.is_none()
            && self.config.lane.includes(&JobKind::NightlyRefit)
        {
            let _ = crate::model_fit::enqueue_pending(&self.pool, &self.config, now).await?;
        }
        if self.config.lane.includes(&JobKind::PublishSite) {
            let _ = jobs::enqueue_pending_publication(&self.pool, now).await?;
        }
        let claimed = if self.config.native_endpoint.is_some() {
            jobs::claim_refit(&self.pool, self.config.lease_seconds, now).await?
        } else {
            jobs::claim(&self.pool, self.config.lease_seconds, now, self.config.lane).await?
        };
        let Some(job) = claimed else {
            return Ok(None);
        };
        // Read before the snapshot: a request committed during publication then
        // makes the completion enqueue a successor.
        let observed = if job.kind == JobKind::PublishSite {
            Some(jobs::publication_generation(&self.pool).await?)
        } else {
            None
        };
        tracing::info!(
            job = %job.id,
            kind = job.kind.as_str(),
            attempts = job.attempts,
            "job claimed"
        );
        let started = std::time::Instant::now();
        let renewal = self.spawn_renewal(&job);
        let executed = self
            .execute(&job)
            .instrument(tracing::info_span!("job", job = %job.id, kind = job.kind.as_str()))
            .await;
        renewal.abort();
        tracing::info!(
            job = %job.id,
            kind = job.kind.as_str(),
            ok = executed.is_ok(),
            elapsed_seconds = started.elapsed().as_secs_f64(),
            "job finished"
        );
        match executed {
            Ok(()) => {
                if let Some(observed) = observed {
                    jobs::complete_publish(&self.pool, &job.id, job.attempts, observed, now)
                        .await?;
                } else {
                    jobs::complete(&self.pool, &job.id, job.attempts).await?;
                }
                Ok(Some(job.id))
            }
            Err(error) => {
                match observed {
                    Some(observed) => {
                        jobs::fail_publish(
                            &self.pool,
                            &job.id,
                            job.attempts,
                            observed,
                            self.config.max_attempts,
                            now,
                            error.permanent(),
                        )
                        .await?;
                    }
                    None => {
                        jobs::fail(
                            &self.pool,
                            &job.id,
                            job.attempts,
                            self.config.max_attempts,
                            now,
                            error.permanent(),
                        )
                        .await?;
                    }
                }
                Err(error)
            }
        }
    }

    fn spawn_renewal(&self, job: &ClaimedJob) -> tokio::task::JoinHandle<()> {
        let pool = self.pool.clone();
        let id = job.id.clone();
        let attempts = job.attempts;
        let lease_seconds = self.config.lease_seconds;
        tokio::spawn(async move {
            let period = (lease_seconds / 3).max(1);
            loop {
                tokio::time::sleep(Duration::from_secs(u64::try_from(period).unwrap_or(1))).await;
                match jobs::renew(&pool, &id, attempts, lease_seconds, now_unix()).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(job = %id, "lease lost; this attempt must not commit");
                        break;
                    }
                    Err(error) => tracing::warn!(%error, job = %id, "lease renewal failed"),
                }
            }
        })
    }

    pub async fn run_until_idle(&self) -> Result<usize> {
        self.run_until_idle_bounded(usize::MAX, Duration::MAX).await
    }

    /// Fails once `max_jobs` have run or `deadline` passes; the clock is read between jobs.
    pub async fn run_until_idle_bounded(
        &self,
        max_jobs: usize,
        deadline: Duration,
    ) -> Result<usize> {
        let started = std::time::Instant::now();
        let mut completed = 0;
        while self.run_once().await?.is_some() {
            trim_after_job();
            completed += 1;
            if completed >= max_jobs {
                return Err(WorkerError::Job(format!(
                    "drained {completed} jobs without reaching idle; a job is re-enqueuing itself"
                )));
            }
            if started.elapsed() > deadline {
                return Err(WorkerError::Job(format!(
                    "drained {completed} jobs in {:?} without reaching idle",
                    started.elapsed()
                )));
            }
        }
        Ok(completed)
    }

    pub async fn run_until(&self, shutdown: impl Future<Output = ()>) -> Result<()> {
        let mut shutdown = std::pin::pin!(shutdown);
        if self.config.native_endpoint.is_some() {
            return Err(WorkerError::Data(
                "native endpoint certification requires one-shot execution".to_owned(),
            ));
        }
        loop {
            tokio::select! {
                biased;
                () = &mut shutdown => return Ok(()),
                () = std::future::ready(()) => {}
            }
            let now = now_unix();
            if self.config.lane.includes(&JobKind::NightlyRefit)
                && jobs::nightly_due(&self.pool, now, self.config.nightly_interval).await?
            {
                jobs::enqueue(
                    &self.pool,
                    &JobPayload::NightlyRefit { bodies: Vec::new() },
                    now,
                )
                .await?;
            }
            if self.config.lane.includes(&JobKind::BlobGc)
                && jobs::blob_gc_due(&self.pool, now, BLOB_GC_INTERVAL_SECONDS).await?
            {
                jobs::enqueue_if_idle(
                    &self.pool,
                    &JobPayload::BlobGc {
                        contribution_id: None,
                    },
                    now,
                )
                .await?;
            }
            match self.run_once().await {
                Ok(Some(_)) => trim_after_job(),
                Ok(None) => {
                    tokio::select! {
                        () = &mut shutdown => return Ok(()),
                        () = tokio::time::sleep(Duration::from_secs(self.config.poll_seconds)) => {}
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "job failed");
                    trim_after_job();
                }
            }
        }
    }

    pub async fn run(&self) -> Result<()> {
        self.run_until(std::future::pending()).await
    }

    async fn refit_bodies(
        &self,
        bodies: &[looklab_upload::BodyId],
        ownership: &jobs::JobOwnership,
    ) -> Result<()> {
        let outcomes = refit::run(&self.pool, &self.config, bodies, ownership).await?;
        self.finish_refit(&outcomes).await
    }

    async fn finish_refit(
        &self,
        outcomes: &[(
            looklab_upload::BodyId,
            looklab_upload::LookSlug,
            RefitOutcome,
        )],
    ) -> Result<()> {
        for (body, family, outcome) in outcomes {
            tracing::info!(%body, %family, ?outcome, "refit outcome");
        }
        if !outcomes.is_empty() {
            jobs::enqueue_if_idle(&self.pool, &JobPayload::Bounties, now_unix()).await?;
            jobs::enqueue_if_idle(&self.pool, &JobPayload::CardVerification, now_unix()).await?;
        }
        if outcomes
            .iter()
            .any(|(_, _, outcome)| matches!(outcome, RefitOutcome::Published(_)))
        {
            let _ = jobs::request_publish(&self.pool, now_unix()).await?;
        }
        Ok(())
    }

    async fn score_contribution(
        &self,
        contribution_id: &looklab_server::ContributionId,
        ownership: &jobs::JobOwnership,
    ) -> Result<()> {
        use looklab_schema::{
            Applicability, ModelSubject, ProjectionUse, QualificationCapability, ScopeKey,
        };
        use looklab_server::model_store;

        let contribution = db::contribution(&self.pool, contribution_id).await?;
        if contribution.status == db::ContributionStatus::Withdrawn
            || contribution.deferred_until.is_some()
            || contribution.render_class == looklab_upload::RenderClass::Monochrome
        {
            return Ok(());
        }
        if contribution.intent == db::ContributionIntent::Card {
            return cards::validate(&self.pool, &self.config, contribution_id).await;
        }
        if crate::body::TransformDir::new(&self.config.transforms)
            .load_optional(&contribution.body)?
            .is_none()
        {
            return Ok(());
        }
        let resources = crate::body::published_data_dir(&self.pool, &self.config)
            .await?
            .load(&contribution.body)?;
        let Some((realization, _)) = crate::pool::realization_scope(&resources, &contribution)?
        else {
            return Ok(());
        };
        let subject = ModelSubject::BodyRealization { realization }.key();
        let mut conn = self.pool.acquire().await?;
        let mut projections =
            model_store::current_projections(&mut conn, &subject, ProjectionUse::QualifiedMatch)
                .await?;
        drop(conn);
        projections.retain(|projection| {
            projection.capability == QualificationCapability::NativePrediction
                && projection.applicability == Applicability::Current
        });
        if projections.is_empty() {
            consistency::run(
                &self.pool,
                &self.config,
                contribution_id,
                &ScopeKey::all(),
                &ownership.id,
                ownership.attempts,
            )
            .await?;
        } else {
            for projection in projections {
                consistency::run(
                    &self.pool,
                    &self.config,
                    contribution_id,
                    &projection.scope_key,
                    &ownership.id,
                    ownership.attempts,
                )
                .await?;
            }
        }
        Ok(())
    }

    async fn execute(&self, job: &ClaimedJob) -> Result<()> {
        if self.config.native_endpoint.is_some()
            && !matches!(job.kind, JobKind::NightlyRefit | JobKind::RevertRefit)
        {
            return Err(WorkerError::Data(
                "native endpoint certification requires a refit job".to_owned(),
            ));
        }
        match job.payload()? {
            JobPayload::ModelAssessment { request } => {
                crate::model_assessment::run(&self.pool, &self.config, &request, &job.ownership())
                    .await
            }
            JobPayload::RootContextPrepare {
                contribution_id,
                scope,
            } => {
                crate::root_context_binding::prepare(
                    &self.pool,
                    &self.config,
                    &contribution_id,
                    &scope,
                )
                .await
            }
            JobPayload::ConsistencyScore { contribution_id } => {
                self.score_contribution(&contribution_id, &job.ownership())
                    .await
            }
            JobPayload::HonestDuplicateMerge => duplicates::run(&self.pool).await,
            JobPayload::NightlyRefit { bodies } => {
                if self.config.native_endpoint.is_none() {
                    gc::run(&self.pool, &self.config, None).await?;
                }
                self.refit_bodies(&bodies, &job.ownership()).await
            }
            JobPayload::RevertRefit => {
                let outcomes =
                    refit::run_forced(&self.pool, &self.config, &job.ownership()).await?;
                self.finish_refit(&outcomes).await
            }
            JobPayload::CalibrationRelease(request) => {
                crate::model_fit::calibrate(&self.pool, &self.config, &job.ownership(), &request)
                    .await
            }
            JobPayload::FamilyUpdate(request) => {
                let outcomes = crate::model_fit::fit_family_job(
                    &self.pool,
                    &self.config,
                    &job.ownership(),
                    &request,
                )
                .await?;
                self.finish_refit(&outcomes).await
            }
            JobPayload::RealizationFit(request) => {
                let outcomes = crate::model_fit::fit_realization_job(
                    &self.pool,
                    &self.config,
                    &job.ownership(),
                    &request,
                )
                .await?;
                self.finish_refit(&outcomes).await
            }
            JobPayload::BlobGc { contribution_id } => {
                gc::run(&self.pool, &self.config, contribution_id.as_ref()).await
            }
            JobPayload::Bounties => bounties::run(&self.pool, &self.config, &job.ownership()).await,
            JobPayload::CardVerification => cards::run(&self.pool, &self.config).await,
            JobPayload::LutRebase => {
                lut_rebase::run(&self.pool, &self.config, &job.ownership()).await
            }
            JobPayload::LutImport { proposal_id } => {
                lut_import::run(&self.pool, &self.config, &job.ownership(), &proposal_id).await
            }
            JobPayload::PublishSite => {
                self.publish_owned(&job.ownership()).await?;
                Ok(())
            }
        }
    }
}

impl core::fmt::Debug for Worker {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("Worker")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// Returns a finished job's freed heap to the OS when the unit opts in.
///
/// glibc keeps freed blocks in its arenas after a job; a long-lived worker
/// otherwise holds the job's peak RSS until restarted. The NixOS module sets
/// `LOOKLAB_TRIM_AFTER_JOB=1` for the fit lane.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_after_job() {
    if std::env::var_os("LOOKLAB_TRIM_AFTER_JOB").is_none() {
        return;
    }
    trim_freed_heap();
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_after_job() {}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_freed_heap() {
    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    // SAFETY: malloc_trim releases only free arena pages; zero is the
    // documented no-pad argument and the return value is a status bit.
    #[allow(unsafe_code)]
    unsafe {
        malloc_trim(0);
    }
}

#[cfg(all(test, target_os = "linux", target_env = "gnu"))]
mod tests {
    #[test]
    fn trim_freed_heap_accepts_a_freed_block() {
        let mut blocks: Vec<Vec<u8>> = (0..32).map(|_| vec![7_u8; 1 << 20]).collect();
        blocks.clear();
        super::trim_freed_heap();
    }
}

#[cfg(test)]
mod endpoint_execution_tests {
    use super::*;

    #[tokio::test]
    async fn endpoint_on_non_fit_lane_is_rejected_before_creating_runtime_roots() {
        let root = tempfile::TempDir::new().expect("runtime root");
        let db = root.path().join("private.sqlite3");
        let blobs = root.path().join("blobs");
        let mut config = WorkerConfig::new(&db, &blobs);
        config.native_endpoint = Some(root.path().join("endpoint.json"));
        assert!(matches!(
            Worker::open(config).await,
            Err(WorkerError::Data(_))
        ));
        assert!(!db.exists());
        assert!(!blobs.exists());
    }
}
