// SPDX-License-Identifier: AGPL-3.0-or-later

use std::collections::BTreeSet;

use looklab_fit::{FitOptions, OutlierReason, Verdict, score_controlled};
use looklab_schema::{
    BodyRealizationId, ContributorRef, ImageRef, LookId, ModelReportId, ModelSubject,
    ModelVersionId, ProjectionUse, QualificationCapability, RealizationRevisionId, ScopeKey,
    Sha256Hex, SubjectKey,
};
use looklab_server::ContributionId;
use looklab_trust::TrustParams;
use sha2::{Digest, Sha256};
use sqlx::{SqliteConnection, SqlitePool};
use std::ops::ControlFlow;

use crate::assessment::PinnedModes;
use crate::config::WorkerConfig;
use crate::db::{self, ContributionIntent, ImageId, ImageOutcome};
use crate::error::Result;
use crate::jobs::{JobKind, JobPayload};
use crate::pool::{self, EvidenceScope};
use crate::roots;
use crate::weights;
use looklab_server::model_store::{
    self, DiagnosticImageStats, DiagnosticVerdict, DiagnosticWeightComponents, JobLease,
    NumericalSources, QualifiedImageOutcome, QualifiedImageStats, QualifiedImageWrite,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConsistencyOutcome {
    /// Scores were written to the qualified image statistics.
    Qualified,
    /// Scores were written to the subject's diagnostic store.
    Experimental,
    /// The selected qualification changed while scoring; nothing was written.
    Superseded,
    /// The contribution has no scorable evidence in the requested scope.
    Skipped,
}

struct ExperimentalPass {
    snapshot: pool::ConsistencySnapshot,
    input: Sha256Hex,
    prior: Sha256Hex,
    job: looklab_server::JobId,
    attempts: i64,
}

impl ExperimentalPass {
    fn lease(&self) -> JobLease<'_> {
        JobLease {
            job: &self.job,
            attempts: self.attempts,
        }
    }
}

fn digest<T: serde::Serialize + ?Sized>(value: &T) -> Result<Sha256Hex> {
    Ok(Sha256Hex::from_bytes(
        Sha256::digest(serde_json::to_vec(value)?).into(),
    ))
}

fn reusable_verdict_state(stats: &[DiagnosticImageStats]) -> bool {
    stats.iter().all(|stat| {
        stat.z.is_finite()
            && stat.rms_de.is_finite()
            && diagnostic_verdict(Verdict::from_z(
                stat.z,
                stat.verdict == DiagnosticVerdict::Quarantined,
            )) == stat.verdict
    })
}

async fn experimental_current(
    conn: &mut SqliteConnection,
    config: &WorkerConfig,
    subject: &SubjectKey,
    pass: &ExperimentalPass,
) -> Result<bool> {
    // The pool digest separately binds and rechecks the entire observed
    // dependency inventory, including append-only arrivals.
    let sources = crate::source_identity::sources().storage();
    if !model_store::execution_current(conn, pass.lease(), &sources, &[], &[]).await? {
        return Ok(false);
    }
    if model_store::current_projections(conn, subject, ProjectionUse::QualifiedMatch)
        .await?
        .iter()
        .any(|projection| {
            projection.capability == QualificationCapability::NativePrediction
                && projection.applicability.is_current()
        })
    {
        return Ok(false);
    }
    pool::consistency_snapshot_matches(conn, config, &pass.snapshot).await
}

async fn requeue_experimental(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    lease: JobLease<'_>,
) -> Result<()> {
    model_store::release_experimental_consistency_scope(conn, subject, lease).await?;
    // An old attempt cannot requeue a newer claimant. The ordinary completion
    // update also requires `running`, so it cannot consume this successor.
    sqlx::query(
        "UPDATE jobs SET status = 'queued', locked_until = NULL, run_after = ?
        WHERE id = ? AND attempts = ? AND status = 'running'",
    )
    .bind(crate::clock::now_unix() + 30)
    .bind(lease.job.as_str())
    .bind(lease.attempts)
    .execute(conn)
    .await?;
    Ok(())
}

async fn attach_experimental(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    contribution: &ContributionId,
    lease: JobLease<'_>,
    pass: i64,
) -> Result<ConsistencyOutcome> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM model_diagnostic_image_stats s
         JOIN contribution_images i ON i.id = s.image_id
         WHERE s.subject_key = ? AND i.contribution_id = ?",
    )
    .bind(subject.as_str())
    .bind(contribution.as_str())
    .fetch_one(&mut *conn)
    .await?;
    if !model_store::attach_experimental_consistency_job(
        conn,
        lease,
        pass,
        usize::try_from(count).map_err(|_| {
            crate::error::WorkerError::Data("invalid scored image count".to_owned())
        })?,
    )
    .await?
    {
        return Ok(ConsistencyOutcome::Superseded);
    }
    model_store::release_experimental_consistency_scope(conn, subject, lease).await?;
    Ok(if count == 0 {
        ConsistencyOutcome::Skipped
    } else {
        ConsistencyOutcome::Experimental
    })
}

#[allow(clippy::too_many_arguments)]
async fn prepare_experimental(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    contribution: &db::ContributionRow,
    realization: &BodyRealizationId,
    look: &looklab_upload::LookSlug,
    subject: &SubjectKey,
    job: &crate::jobs::JobId,
    attempts: i64,
    options: &FitOptions,
) -> Result<ControlFlow<ConsistencyOutcome, ExperimentalPass>> {
    let snapshot =
        pool::consistency_snapshot(db_pool, config, &contribution.body, look, realization).await?;
    let input = digest(&(
        crate::source_identity::consistency_identity(),
        &snapshot.digest,
        options,
    ))?;
    let mut pass = ExperimentalPass {
        snapshot,
        input,
        prior: Sha256Hex::from_bytes([0; 32]),
        job: looklab_server::JobId::try_from(job.as_str())
            .map_err(|error| crate::error::WorkerError::Data(error.to_string()))?,
        attempts,
    };
    let mut tx = model_store::begin_immediate(db_pool).await?;
    if !experimental_current(&mut tx, config, subject, &pass).await? {
        requeue_experimental(&mut tx, subject, pass.lease()).await?;
        tx.commit().await?;
        return Ok(ControlFlow::Break(ConsistencyOutcome::Superseded));
    }
    model_store::register_subject(
        &mut tx,
        &ModelSubject::BodyRealization {
            realization: realization.clone(),
        },
        crate::clock::now_unix(),
    )
    .await?;
    if !model_store::claim_experimental_consistency_scope(
        &mut tx,
        subject,
        pass.lease(),
        crate::clock::now_unix(),
    )
    .await?
    {
        requeue_experimental(&mut tx, subject, pass.lease()).await?;
        tx.commit().await?;
        return Ok(ControlFlow::Break(ConsistencyOutcome::Superseded));
    }
    let previous = model_store::diagnostic_image_stats(&mut tx, subject).await?;
    pass.prior = digest(&previous)?;
    if reusable_verdict_state(&previous)
        && let Some(id) = model_store::find_experimental_consistency_pass(
            &mut tx,
            subject,
            &pass.input,
            &pass.prior,
        )
        .await?
    {
        let outcome =
            attach_experimental(&mut tx, subject, &contribution.id, pass.lease(), id).await?;
        tx.commit().await?;
        return Ok(ControlFlow::Break(outcome));
    }
    tx.commit().await?;
    Ok(ControlFlow::Continue(pass))
}

fn scoring_options(config: &WorkerConfig) -> FitOptions {
    FitOptions {
        seed: config.seed,
        max_samples_per_image: config.max_samples_per_image,
        ..FitOptions::default()
    }
}

pub async fn run(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    contribution_id: &ContributionId,
    scope: &ScopeKey,
    job: &crate::jobs::JobId,
    attempts: i64,
) -> Result<ConsistencyOutcome> {
    let contribution = db::contribution(db_pool, contribution_id).await?;
    if contribution.status == db::ContributionStatus::Withdrawn
        || contribution.intent == ContributionIntent::Card
        || contribution.deferred_until.is_some()
        || contribution.render_class == looklab_upload::RenderClass::Monochrome
    {
        return Ok(ConsistencyOutcome::Skipped);
    }
    let data = crate::body::published_data_dir(db_pool, config).await?;
    let resources = data.load(&contribution.body)?;
    let Some((realization, look)) = pool::realization_scope(&resources, &contribution)? else {
        return Ok(ConsistencyOutcome::Skipped);
    };
    let subject = ModelSubject::BodyRealization {
        realization: realization.clone(),
    }
    .key();

    let mut conn = db_pool.acquire().await?;
    let selection = model_store::qualified_selection(
        &mut conn,
        &subject,
        QualificationCapability::NativePrediction,
        scope,
    )
    .await?;
    drop(conn);

    let now = crate::clock::now_unix();
    let mut qualified_write = None;
    if let Some(selection) = &selection {
        let Some(candidate) = selection.projection.selected_candidate.clone() else {
            return Ok(ConsistencyOutcome::Superseded);
        };
        let Some(report_id) = selection.projection.selected_report else {
            return Ok(ConsistencyOutcome::Superseded);
        };
        let server_job = looklab_server::JobId::try_from(job.as_str())
            .map_err(|error| crate::error::WorkerError::Data(error.to_string()))?;
        let mut conn = db_pool.acquire().await?;
        let mut dependencies =
            model_store::dependencies(&mut conn, "report", &report_id.to_hex()).await?;
        if let ModelVersionId::BodyRealization { realization } = &candidate {
            let revision = RealizationRevisionId::for_version(realization);
            dependencies.extend(
                model_store::dependencies(&mut conn, "realization_revision", revision.as_str())
                    .await?,
            );
        }
        let snapshot = model_store::dependency_snapshot(&mut conn, &dependencies).await?;
        drop(conn);
        qualified_write = Some((candidate, report_id, server_job, snapshot));
    }

    let pinned = match &selection {
        Some(selection) => {
            let Some(candidate) = &selection.projection.selected_candidate else {
                return Ok(ConsistencyOutcome::Skipped);
            };
            let mut conn = db_pool.acquire().await?;
            match crate::model_fit::pinned_modes_for_candidate(&mut conn, config, candidate).await?
            {
                Some(pinned) => pinned,
                None => return Ok(ConsistencyOutcome::Skipped),
            }
        }
        None => PinnedModes::default(),
    };
    let (evidence_scope, qualified) = match &selection {
        Some(selection) => (
            EvidenceScope::Qualified {
                report: selection.report.scope.clone(),
                mask: selection.report.supported_mask.clone(),
                pinned,
            },
            true,
        ),
        None => (EvidenceScope::Experimental, false),
    };

    let scores = if qualified {
        let candidate = selection
            .as_ref()
            .and_then(|selection| selection.projection.selected_candidate.clone());
        match candidate {
            Some(candidate) => {
                let mut conn = db_pool.acquire().await?;
                let stats =
                    model_store::qualified_image_stats(&mut conn, &subject, &candidate, scope)
                        .await?;
                drop(conn);
                let mut scores = weights::ConsistencyScores::new();
                for stat in stats {
                    let Some(image) = ImageId::parse(stat.image.as_str()) else {
                        continue;
                    };
                    scores.insert(
                        image,
                        match stat.verdict {
                            DiagnosticVerdict::Accepted => ImageOutcome::Accepted,
                            DiagnosticVerdict::DownWeighted => ImageOutcome::DownWeighted,
                            DiagnosticVerdict::Quarantined => ImageOutcome::Quarantined,
                        },
                    );
                }
                scores
            }
            None => weights::ConsistencyScores::new(),
        }
    } else {
        weights::ConsistencyScores::new()
    };

    crate::duplicates::run(db_pool).await?;
    let options = scoring_options(config);
    // Recipe-triggered work has different downstream side effects. Only an
    // experimental native trigger can reuse this exact transition.
    let experimental = if !qualified
        && contribution.intent == ContributionIntent::Native
        && *scope == ScopeKey::all()
    {
        match prepare_experimental(
            db_pool,
            config,
            &contribution,
            &realization,
            &look,
            &subject,
            job,
            attempts,
            &options,
        )
        .await?
        {
            ControlFlow::Continue(pass) => Some(pass),
            ControlFlow::Break(outcome) => return Ok(outcome),
        }
    } else {
        None
    };
    let mut pool = pool::build(
        db_pool,
        config,
        &contribution.body,
        &look,
        &realization,
        &evidence_scope,
    )
    .await?;
    if let Some(pass) = &experimental
        && pool.consistency_snapshot.as_ref() != Some(&pass.snapshot)
    {
        let mut tx = model_store::begin_immediate(db_pool).await?;
        requeue_experimental(&mut tx, &subject, pass.lease()).await?;
        tx.commit().await?;
        return Ok(ConsistencyOutcome::Superseded);
    }
    pool::resolve_contributors(std::slice::from_mut(&mut pool))?;
    let roots = roots::load(&pool, &scores)?;
    let params = TrustParams::default();
    let weighted = weights::weigh(&pool, &params, &roots.weights, &scores)?;
    let contributors = weights::contributor_index(&pool, &scores);
    let entries = weighted.fit_entries(&pool);
    let images = weights::fit_images(&pool, &weighted, &contributors);
    let (indices, fit_images): (Vec<usize>, Vec<looklab_fit::FitImage>) =
        entries.iter().map(|(index, _)| *index).zip(images).unzip();
    if indices.is_empty() {
        if let Some(pass) = &experimental {
            let mut tx = model_store::begin_immediate(db_pool).await?;
            if !experimental_current(&mut tx, config, &subject, pass).await?
                || !model_store::owns_experimental_consistency_scope(
                    &mut tx,
                    &subject,
                    pass.lease(),
                )
                .await?
            {
                requeue_experimental(&mut tx, &subject, pass.lease()).await?;
                tx.commit().await?;
                return Ok(ConsistencyOutcome::Superseded);
            }
            model_store::release_experimental_consistency_scope(&mut tx, &subject, pass.lease())
                .await?;
            tx.commit().await?;
        }
        return Ok(ConsistencyOutcome::Skipped);
    }
    let epoch = pool
        .resources
        .schema
        .epochs
        .iter()
        .find(|epoch| epoch.id == realization.epoch.get())
        .ok_or_else(|| {
            crate::error::WorkerError::Data(format!(
                "epoch {} is not in the schema of {}",
                realization.epoch.get(),
                contribution.body
            ))
        })?;
    let result = score_controlled(
        &fit_images,
        &pool.resources.schema,
        epoch,
        &realization.native_sim,
        &options,
    )?;

    let excluded: BTreeSet<usize> = result.excluded.iter().map(|image| image.index).collect();
    if qualified {
        let mut conn = db_pool.acquire().await?;
        let current = model_store::qualified_selection(
            &mut conn,
            &subject,
            QualificationCapability::NativePrediction,
            scope,
        )
        .await?;
        drop(conn);
        let Some(current) = current else {
            return Ok(ConsistencyOutcome::Superseded);
        };
        if !current.projection.applicability.is_current()
            || current.report != selection.as_ref().expect("qualified selection").report
        {
            return Ok(ConsistencyOutcome::Superseded);
        }
        let Some((candidate, report_id, server_job, snapshot)) = qualified_write.as_ref() else {
            return Ok(ConsistencyOutcome::Superseded);
        };
        let mut conn = db_pool.acquire().await?;
        let quarantined =
            model_store::prior_qualified_quarantines(&mut conn, &subject, candidate, scope).await?;
        drop(conn);
        let mut chart_accepted = false;
        for ((index, stats), position) in indices
            .iter()
            .copied()
            .zip(&result.image_stats)
            .zip(0_usize..)
        {
            if excluded.contains(&position) {
                continue;
            }
            let image = &pool.images[index];
            let entry = weighted.get(&image.image.id);
            let image_ref = ImageRef::new(image.image.id.as_str())
                .map_err(|error| crate::error::WorkerError::Data(error.to_string()))?;
            let verdict = Verdict::from_z(stats.z, quarantined.contains(&image_ref));
            chart_accepted |= contribution.kind == looklab_upload::ContributionKind::Chart
                && image.contribution.id == *contribution_id
                && image.is_eligible()
                && image.role == pool::EvidenceRole::Native
                && verdict != Verdict::Quarantine
                && scores.get(&image.image.id).is_none();
            let qualified_stats = QualifiedImageStats {
                image: image_ref,
                rms_de: stats.rms_de,
                z: stats.z,
                verdict: diagnostic_verdict(verdict),
                reason: stats.reason.map(reason_name),
                weight_components: DiagnosticWeightComponents {
                    look: entry.map(|entry| entry.look_weight).unwrap_or(0.0),
                    body: entry.map(|entry| entry.body_weight).unwrap_or(0.0),
                    contributor: ContributorRef::new(image.contributor.to_string())
                        .map_err(|error| crate::error::WorkerError::Data(error.to_string()))?,
                },
            };
            let sources = NumericalSources {
                fitter: selection
                    .as_ref()
                    .expect("qualified selection")
                    .report
                    .provenance
                    .fitter
                    .clone(),
                evaluator: selection
                    .as_ref()
                    .expect("qualified selection")
                    .report
                    .provenance
                    .evaluator
                    .clone(),
                model: selection
                    .as_ref()
                    .expect("qualified selection")
                    .report
                    .provenance
                    .model
                    .clone(),
            };
            let write = QualifiedImageWrite {
                subject: &subject,
                sources: &sources,
                candidate,
                scope_key: scope,
                report: report_id,
                stats: &qualified_stats,
                lease: model_store::JobLease {
                    job: server_job,
                    attempts,
                },
                snapshot,
            };
            if let QualifiedImageOutcome::Rejected(_) =
                model_store::write_qualified_image_stats_fenced(db_pool, &write, now).await?
            {
                return Ok(ConsistencyOutcome::Superseded);
            }
        }
        let mut tx = model_store::begin_immediate(db_pool).await?;
        let family = LookId::new(look.as_str())
            .map_err(|error| crate::error::WorkerError::Data(error.to_string()))?;
        let native_family = (contribution.intent == ContributionIntent::Native).then_some(&family);
        model_store::note_fit_evidence(&mut tx, &realization, native_family, now).await?;
        if chart_accepted {
            model_store::note_body_calibration_change(&mut tx, &contribution.body, now).await?;
        }
        tx.commit().await?;
        return Ok(ConsistencyOutcome::Qualified);
    }

    let mut tx = model_store::begin_immediate(db_pool).await?;
    let previous_stats = model_store::diagnostic_image_stats(&mut tx, &subject).await?;
    if let Some(pass) = &experimental
        && (!experimental_current(&mut tx, config, &subject, pass).await?
            || !model_store::owns_experimental_consistency_scope(&mut tx, &subject, pass.lease())
                .await?
            || digest(&previous_stats)? != pass.prior)
    {
        requeue_experimental(&mut tx, &subject, pass.lease()).await?;
        tx.commit().await?;
        return Ok(ConsistencyOutcome::Superseded);
    }
    // Rows that predate the model store reach scoring before any refit registered them.
    model_store::register_subject(
        &mut tx,
        &ModelSubject::BodyRealization {
            realization: realization.clone(),
        },
        now,
    )
    .await?;
    let quarantined = |stats: &[DiagnosticImageStats]| -> BTreeSet<ImageRef> {
        stats
            .iter()
            .filter(|stat| stat.verdict == DiagnosticVerdict::Quarantined)
            .map(|stat| stat.image.clone())
            .collect()
    };
    let previous = quarantined(&previous_stats);
    let mut stats = Vec::new();
    for ((index, image_stats), position) in indices
        .iter()
        .copied()
        .zip(&result.image_stats)
        .zip(0_usize..)
    {
        if excluded.contains(&position) {
            continue;
        }
        let image = &pool.images[index];
        let entry = weighted.get(&image.image.id);
        let image_ref = ImageRef::new(image.image.id.as_str())
            .map_err(|error| crate::error::WorkerError::Data(error.to_string()))?;
        let verdict = Verdict::from_z(image_stats.z, previous.contains(&image_ref));
        stats.push(DiagnosticImageStats {
            image: image_ref,
            rms_de: image_stats.rms_de,
            z: image_stats.z,
            verdict: diagnostic_verdict(verdict),
            reason: image_stats.reason.map(reason_name),
            weight_components: DiagnosticWeightComponents {
                look: entry.map(|entry| entry.look_weight).unwrap_or(0.0),
                body: entry.map(|entry| entry.body_weight).unwrap_or(0.0),
                contributor: ContributorRef::new(image.contributor.to_string())
                    .map_err(|error| crate::error::WorkerError::Data(error.to_string()))?,
            },
        });
    }
    model_store::clear_diagnostic_image_stats(&mut tx, &subject).await?;
    for stat in &stats {
        model_store::write_diagnostic_image_stats(&mut tx, &subject, stat, now).await?;
    }
    // Experimental fits leave out diagnostic quarantines, so a changed set schedules a refit.
    if quarantined(&stats) != previous {
        let family = LookId::new(look.as_str())
            .map_err(|error| crate::error::WorkerError::Data(error.to_string()))?;
        let native_family = (contribution.intent == ContributionIntent::Native).then_some(&family);
        model_store::note_fit_evidence(&mut tx, &realization, native_family, now).await?;
    }
    if let Some(pass) = &experimental {
        let output = model_store::diagnostic_image_stats(&mut tx, &subject).await?;
        let id = model_store::record_experimental_consistency_pass(
            &mut tx,
            &subject,
            &pass.input,
            &pass.prior,
            &digest(&output)?,
            now,
        )
        .await?;
        let outcome =
            attach_experimental(&mut tx, &subject, contribution_id, pass.lease(), id).await?;
        if outcome == ConsistencyOutcome::Superseded {
            tx.rollback().await?;
            return Ok(outcome);
        }
        tx.commit().await?;
        return Ok(outcome);
    }
    tx.commit().await?;
    Ok(ConsistencyOutcome::Experimental)
}

/// The scorable contributions of `realization`.
pub async fn realization_contributions(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    realization: &BodyRealizationId,
) -> Result<Vec<ContributionId>> {
    let data = crate::body::published_data_dir(db_pool, config).await?;
    let mut resources = None;
    let mut contributions = Vec::new();
    for contribution in db::all_contributions(db_pool).await? {
        if contribution.body.as_str() != realization.body.as_str()
            || contribution.intent == ContributionIntent::Card
            || contribution.render_class == looklab_upload::RenderClass::Monochrome
        {
            continue;
        }
        if resources.is_none() {
            resources = Some(data.load(&contribution.body)?);
        }
        let Some(resources) = &resources else {
            continue;
        };
        if pool::realization_scope(resources, &contribution)?
            .is_some_and(|(scope, _)| &scope == realization)
        {
            contributions.push(contribution.id);
        }
    }
    Ok(contributions)
}

/// Applies [`note_native_selection`] to every current native qualified selection that
/// holds no verdict, covering selections made before selection queued its own rescoring.
pub async fn enqueue_unscored_selections(
    db_pool: &SqlitePool,
    config: &WorkerConfig,
    now: i64,
) -> Result<()> {
    let mut conn = db_pool.acquire().await?;
    let subjects = model_store::subjects(&mut conn).await?;
    drop(conn);
    for subject in subjects {
        let ModelSubject::BodyRealization { realization } = subject else {
            continue;
        };
        let key = ModelSubject::BodyRealization {
            realization: realization.clone(),
        }
        .key();
        let mut conn = db_pool.acquire().await?;
        let mut unscored = Vec::new();
        for projection in
            model_store::current_projections(&mut conn, &key, ProjectionUse::QualifiedMatch).await?
        {
            if projection.capability != QualificationCapability::NativePrediction
                || !projection.applicability.is_current()
            {
                continue;
            }
            let (Some(candidate), Some(report)) =
                (projection.selected_candidate, projection.selected_report)
            else {
                continue;
            };
            if model_store::qualified_image_stats(
                &mut conn,
                &key,
                &candidate,
                &projection.scope_key,
            )
            .await?
            .is_empty()
            {
                unscored.push((projection.scope_key, candidate, report));
            }
        }
        drop(conn);
        if unscored.is_empty() {
            continue;
        }
        let contributions = match realization_contributions(db_pool, config, &realization).await {
            Ok(contributions) => contributions,
            Err(error) => {
                tracing::warn!(body = %realization.body, %error, "skipping qualified rescoring");
                continue;
            }
        };
        let mut tx = model_store::begin_immediate(db_pool).await?;
        for (scope_key, candidate, report) in &unscored {
            note_native_selection(
                &mut tx,
                &key,
                scope_key,
                candidate,
                report,
                &contributions,
                now,
            )
            .await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

/// What a qualified native selection did about rescoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionRescoring {
    /// A qualification event: the selection becomes the subject's rescoring pass and its
    /// pool is queued for rescoring.
    Queued,
    /// The selection's inputs match the pass's, so it changed only in verdicts. It takes
    /// the pass's verdicts and queues nothing.
    Inherited,
    /// The selection is the pass's own and already holds its verdicts.
    Scored,
}

/// Records the selection of `candidate` under `report` for qualified native prediction in
/// `scope_key`. Only a selection whose inputs differ from those of the subject's latest
/// rescoring pass queues rescoring of `contributions`.
pub async fn note_native_selection(
    conn: &mut SqliteConnection,
    subject: &SubjectKey,
    scope_key: &ScopeKey,
    candidate: &ModelVersionId,
    report: &ModelReportId,
    contributions: &[ContributionId],
    now: i64,
) -> Result<SelectionRescoring> {
    let inputs = model_store::selection_inputs(conn, report).await?;
    let pass = model_store::rescoring_pass(conn, subject, scope_key).await?;
    let pass_candidate = match &pass {
        Some(pass) => model_store::report(conn, &pass.report)
            .await?
            .map(|stored| stored.report.candidate),
        None => None,
    };
    if let Some(pass) = &pass
        && pass.inputs == inputs
    {
        if let Some(source) = &pass_candidate
            && source != candidate
            && model_store::inherit_qualified_image_stats(
                conn, subject, scope_key, source, candidate, report,
            )
            .await?
                > 0
        {
            return Ok(SelectionRescoring::Inherited);
        }
        if !model_store::qualified_image_stats(conn, subject, candidate, scope_key)
            .await?
            .is_empty()
        {
            return Ok(SelectionRescoring::Scored);
        }
        // The pass has written no verdict yet.
        enqueue_rescoring(conn, contributions, now).await?;
        return Ok(SelectionRescoring::Queued);
    }
    let prior = match (&pass, &pass_candidate) {
        (Some(pass), Some(source))
            if !model_store::qualified_image_stats(conn, subject, source, scope_key)
                .await?
                .is_empty() =>
        {
            Some(pass.report)
        }
        (Some(pass), _) => pass.prior,
        (None, _) => None,
    };
    model_store::record_rescoring_pass(
        conn,
        subject,
        scope_key,
        &model_store::RescoringPass {
            report: *report,
            inputs,
            prior,
        },
        now,
    )
    .await?;
    enqueue_rescoring(conn, contributions, now).await?;
    Ok(SelectionRescoring::Queued)
}

/// Queues one job rescoring the pool `contributions` share, unless one is already queued.
async fn enqueue_rescoring(
    conn: &mut SqliteConnection,
    contributions: &[ContributionId],
    now: i64,
) -> Result<()> {
    let Some(first) = contributions.first() else {
        return Ok(());
    };
    if scoring_jobs_for(conn, contributions, false).await? {
        return Ok(());
    }
    let (kind, payload) = JobPayload::ConsistencyScore {
        contribution_id: first.clone(),
    }
    .encode()?;
    crate::jobs::insert(conn, &kind, &payload, now).await?;
    Ok(())
}

/// Whether a consistency job for one of `contributions` is queued or running.
pub async fn scoring_pending(
    conn: &mut SqliteConnection,
    contributions: &[ContributionId],
) -> Result<bool> {
    scoring_jobs_for(conn, contributions, true).await
}

async fn scoring_jobs_for(
    conn: &mut SqliteConnection,
    contributions: &[ContributionId],
    include_running: bool,
) -> Result<bool> {
    let sql = if include_running {
        "SELECT payload FROM jobs WHERE kind = ? AND status IN ('queued', 'running')"
    } else {
        "SELECT payload FROM jobs WHERE kind = ? AND status = 'queued'"
    };
    let payloads: Vec<String> = sqlx::query_scalar(sql)
        .bind(JobKind::ConsistencyScore.as_str())
        .fetch_all(&mut *conn)
        .await?;
    Ok(payloads.iter().any(|payload| {
        matches!(
            JobPayload::decode(&JobKind::ConsistencyScore, payload),
            Ok(JobPayload::ConsistencyScore { contribution_id })
                if contributions.contains(&contribution_id)
        )
    }))
}

fn reason_name(reason: OutlierReason) -> String {
    match reason {
        OutlierReason::ExposureLike => "exposure-like".to_owned(),
        OutlierReason::HueUniformCast => "hue-uniform cast".to_owned(),
        OutlierReason::ShoulderOnly => "shoulder-only".to_owned(),
        OutlierReason::ContentCorrelated => "content-correlated".to_owned(),
    }
}

fn diagnostic_verdict(verdict: Verdict) -> DiagnosticVerdict {
    match verdict {
        Verdict::Accept => DiagnosticVerdict::Accepted,
        Verdict::DownWeight => DiagnosticVerdict::DownWeighted,
        Verdict::Quarantine => DiagnosticVerdict::Quarantined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use looklab_schema::{
        AssessedPoint, AssessmentOutcome, BodyId, BodyRealizationVersionId, CellId,
        CombinationBasis, ControlEpochId, DependencyKind, DependencyRef, DependencyTarget,
        DomainId, FamilyTargetId, GaugeId, LookId, MetricKey, ModelReport, OutputEncoding,
        ProbeSetId, RealizationVersion, ReportMetrics, ReportProvenance, ReportScope, RuleRevision,
        SettingCombination, Sha256Hex, SimKey, SupportedMask, TargetVersion,
    };
    use looklab_server::model_store::EvidenceMembership;

    struct Fixture {
        _dir: tempfile::TempDir,
        pool: SqlitePool,
        realization: BodyRealizationId,
        scope: ReportScope,
        contributions: Vec<ContributionId>,
    }

    struct Selected {
        candidate: ModelVersionId,
        report: ModelReportId,
        rescoring: SelectionRescoring,
    }

    impl Fixture {
        fn subject(&self) -> SubjectKey {
            ModelSubject::BodyRealization {
                realization: self.realization.clone(),
            }
            .key()
        }

        fn family(&self) -> LookId {
            LookId::new("classic-chrome").expect("family")
        }
    }

    async fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("temp dir");
        let pool = looklab_server::open_database(&dir.path().join("looklab.sqlite3"))
            .await
            .expect("database");
        model_store::sync_active_numerical_sources_fenced(
            &pool,
            &crate::source_identity::sources().storage(),
            0,
        )
        .await
        .expect("sources");
        Fixture {
            _dir: dir,
            pool,
            realization: BodyRealizationId {
                body: BodyId::new("fujifilm/x-t5").expect("body"),
                epoch: ControlEpochId::new(1),
                native_sim: SimKey::new("classic-chrome").expect("sim"),
            },
            scope: ReportScope {
                points: vec![AssessedPoint {
                    settings: SettingCombination::new(),
                    firmware: None,
                    wb_mode: None,
                }],
                combination_basis: CombinationBasis::Enumerated,
                defaults_assessed: true,
                output_encoding: OutputEncoding::Srgb,
                colour_cells: Vec::new(),
                exposure_cells: Vec::new(),
                assessed_bodies: vec![BodyId::new("fujifilm/x-t5").expect("body")],
                assessed_domain: DomainId::new("qualified-control").expect("domain"),
            },
            contributions: vec![ContributionId::new()],
        }
    }

    async fn record_edges(
        conn: &mut SqliteConnection,
        owner_kind: &str,
        owner_id: &str,
        dependencies: &[DependencyRef],
    ) {
        for dependency in dependencies {
            model_store::register_dependency(conn, dependency, 0)
                .await
                .expect("generation");
            sqlx::query(
                "INSERT INTO model_dependencies
                 (owner_kind, owner_id, kind, target, required, generation)
                 VALUES (?, ?, ?, ?, 1, 0)",
            )
            .bind(owner_kind)
            .bind(owner_id)
            .bind(dependency.kind.as_str())
            .bind(dependency.target.as_str())
            .execute(&mut *conn)
            .await
            .expect("edge");
        }
    }

    fn image_edges(images: &[&str]) -> Vec<DependencyRef> {
        images
            .iter()
            .map(|image| {
                DependencyRef::required(
                    DependencyKind::Image,
                    DependencyTarget::image(&ImageRef::new(*image).expect("image")),
                )
            })
            .collect()
    }

    /// Selects realization `version`, fitted from `images` against family target `target`
    /// with a gauge of its own.
    async fn select(fixture: &Fixture, version: u32, target: u32, images: &[&str]) -> Selected {
        let target = FamilyTargetId {
            family: fixture.family(),
            version: TargetVersion::new(target).expect("target"),
        };
        let realization = BodyRealizationVersionId {
            realization: fixture.realization.clone(),
            version: RealizationVersion::new(version).expect("version"),
            target: target.clone(),
        };
        let candidate = ModelVersionId::BodyRealization {
            realization: realization.clone(),
        };
        let mut conn = fixture.pool.acquire().await.expect("connection");
        record_edges(
            &mut conn,
            "family_head",
            &target.to_key(),
            &image_edges(images),
        )
        .await;
        let mut revision_edges = image_edges(images);
        revision_edges.push(DependencyRef::required(
            DependencyKind::FamilyVersion,
            DependencyTarget::family_version(&target),
        ));
        revision_edges.push(DependencyRef::required(
            DependencyKind::Gauge,
            DependencyTarget::gauge(&GaugeId::new(format!("gauge-{version}")).expect("gauge")),
        ));
        record_edges(
            &mut conn,
            "realization_revision",
            RealizationRevisionId::for_version(&realization).as_str(),
            &revision_edges,
        )
        .await;
        let sources = crate::source_identity::sources();
        let mut metrics = ReportMetrics::new();
        metrics.insert(MetricKey::SupportedCells, 1.0);
        metrics.insert(MetricKey::AssessedCells, 1.0);
        metrics.insert(MetricKey::Coverage, 1.0);
        metrics.insert(MetricKey::MedianDe, 1.0);
        let mut supported_mask = SupportedMask::new();
        supported_mask.insert(CellId::new("cell-0").expect("cell"));
        let report = model_store::insert_report(
            &mut conn,
            &ModelReport {
                subject: ModelSubject::BodyRealization {
                    realization: fixture.realization.clone(),
                },
                candidate: candidate.clone(),
                capability: QualificationCapability::NativePrediction,
                scope: fixture.scope.clone(),
                provenance: ReportProvenance {
                    rule_revision: RuleRevision::new("rule/1").expect("rule"),
                    fitter: sources.fitter.clone(),
                    evaluator: sources.evaluator.clone(),
                    model: sources.model.clone(),
                    probe_set: ProbeSetId::new("v1").expect("probes"),
                    effective_options: Sha256Hex::from_bytes([0; 32]),
                    partition_policy: Sha256Hex::from_bytes([1; 32]),
                    assessment_seeds: vec![1],
                },
                outcome: AssessmentOutcome::Pass,
                metrics,
                native_discrepancy: Default::default(),
                supported_mask,
                limitations: Vec::new(),
                evidence_requests: Vec::new(),
            },
            &[],
            &[],
            &EvidenceMembership::default(),
            0,
        )
        .await
        .expect("report");
        drop(conn);
        let mut tx = model_store::begin_immediate(&fixture.pool)
            .await
            .expect("transaction");
        let rescoring = note_native_selection(
            &mut tx,
            &fixture.subject(),
            &fixture.scope.key(),
            &candidate,
            &report,
            &fixture.contributions,
            0,
        )
        .await
        .expect("selection");
        tx.commit().await.expect("commit");
        Selected {
            candidate,
            report,
            rescoring,
        }
    }

    async fn queued_scoring(fixture: &Fixture) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM jobs WHERE kind = ? AND status = 'queued'")
            .bind(JobKind::ConsistencyScore.as_str())
            .fetch_one(&fixture.pool)
            .await
            .expect("jobs")
    }

    /// Completes the queued rescoring of `selected` with `verdicts`.
    async fn complete_rescoring(
        fixture: &Fixture,
        selected: &Selected,
        verdicts: &[(&str, DiagnosticVerdict)],
    ) {
        let ModelVersionId::BodyRealization { realization } = &selected.candidate else {
            unreachable!("realization candidate");
        };
        let components = serde_json::to_string(&DiagnosticWeightComponents {
            look: 1.0,
            body: 1.0,
            contributor: ContributorRef::new("contributor").expect("contributor"),
        })
        .expect("components");
        for (image, verdict) in verdicts {
            sqlx::query(
                "INSERT INTO model_qualified_image_stats
                 (subject_key, candidate_kind, candidate_id, candidate_target, scope_key,
                  image_id, rms_de, z, verdict, reason, weight_components, report_id,
                  computed_at)
                 VALUES (?, 'body_realization', ?, ?, ?, ?, 1.0, 0.0, ?, NULL, ?, ?, 0)",
            )
            .bind(fixture.subject().as_str())
            .bind(RealizationRevisionId::for_version(realization).as_str())
            .bind(realization.target.to_key())
            .bind(fixture.scope.key().as_str())
            .bind(image)
            .bind(verdict.as_str())
            .bind(&components)
            .bind(selected.report.to_hex())
            .execute(&fixture.pool)
            .await
            .expect("verdict");
        }
        sqlx::query("UPDATE jobs SET status = 'done' WHERE status = 'queued'")
            .execute(&fixture.pool)
            .await
            .expect("job done");
    }

    async fn verdicts(
        fixture: &Fixture,
        candidate: &ModelVersionId,
    ) -> Vec<(String, DiagnosticVerdict)> {
        let mut conn = fixture.pool.acquire().await.expect("connection");
        model_store::qualified_image_stats(
            &mut conn,
            &fixture.subject(),
            candidate,
            &fixture.scope.key(),
        )
        .await
        .expect("verdicts")
        .into_iter()
        .map(|stat| (stat.image.as_str().to_owned(), stat.verdict))
        .collect()
    }

    #[tokio::test]
    async fn a_qualification_event_rescores_once_and_a_verdict_only_refit_not_at_all() {
        let fixture = fixture().await;
        let first = select(&fixture, 1, 1, &["a", "b"]).await;
        assert_eq!(first.rescoring, SelectionRescoring::Queued);
        assert_eq!(queued_scoring(&fixture).await, 1);
        complete_rescoring(
            &fixture,
            &first,
            &[
                ("a", DiagnosticVerdict::Quarantined),
                ("b", DiagnosticVerdict::Accepted),
            ],
        )
        .await;

        // The refit that applied those verdicts made a new family target and gauge from the
        // same evidence.
        let second = select(&fixture, 2, 2, &["a", "b"]).await;
        assert_eq!(second.rescoring, SelectionRescoring::Inherited);
        assert_eq!(queued_scoring(&fixture).await, 0);
        assert_eq!(
            verdicts(&fixture, &second.candidate).await,
            verdicts(&fixture, &first.candidate).await
        );

        let third = select(&fixture, 3, 3, &["a", "b", "c"]).await;
        assert_eq!(third.rescoring, SelectionRescoring::Queued);
        assert_eq!(queued_scoring(&fixture).await, 1);
    }

    #[tokio::test]
    async fn a_rescoring_reads_the_previous_pass_verdicts_as_prior_state() {
        let fixture = fixture().await;
        let first = select(&fixture, 1, 1, &["a", "b"]).await;
        complete_rescoring(
            &fixture,
            &first,
            &[
                ("a", DiagnosticVerdict::Quarantined),
                ("b", DiagnosticVerdict::Accepted),
            ],
        )
        .await;
        let second = select(&fixture, 2, 2, &["a", "b", "c"]).await;
        assert_eq!(second.rescoring, SelectionRescoring::Queued);

        let mut conn = fixture.pool.acquire().await.expect("connection");
        let prior = model_store::prior_qualified_quarantines(
            &mut conn,
            &fixture.subject(),
            &second.candidate,
            &fixture.scope.key(),
        )
        .await
        .expect("prior");
        assert_eq!(prior, BTreeSet::from([ImageRef::new("a").expect("image")]));
    }
}
