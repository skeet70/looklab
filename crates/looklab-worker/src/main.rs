// SPDX-License-Identifier: AGPL-3.0-or-later

use std::num::NonZeroUsize;
use std::path::PathBuf;

use anyhow::Context as _;
use clap::Parser;
use looklab_worker::jobs::{JobKind, JobPayload, Lane};
use looklab_worker::{Worker, WorkerConfig, clock, jobs};

#[derive(Debug, Parser)]
#[command(
    name = "looklab-worker",
    about = "Job runner and static-site publisher."
)]
struct Args {
    /// Server SQLite database.
    #[arg(long)]
    db: PathBuf,
    /// Sample blob directory.
    #[arg(long)]
    blobs: PathBuf,
    /// Body and control-schema snapshots.
    #[arg(long, default_value = "data")]
    data: PathBuf,
    /// Documentation-derived camera catalog directory.
    #[arg(long, default_value = "data/manuals")]
    manuals: PathBuf,
    /// Approved community snapshots; the DB activation row selects the active one.
    #[arg(long, default_value = "data/community")]
    snapshot_dir: PathBuf,
    /// Publication root; receives data/ and site-root.txt.
    #[arg(long, default_value = "site")]
    site: PathBuf,
    /// Fixed camera-to-XYZ matrices, one YAML per body.
    #[arg(long, default_value = "data/transforms")]
    transforms: PathBuf,
    #[arg(long, default_value_t = 0x5eed_1a5e)]
    seed: u64,
    /// Job kinds this process claims.
    #[arg(long, value_enum, default_value = "all")]
    lane: Lane,
    /// Job lease; a restarted process reclaims an interrupted job after at most this long.
    #[arg(long, default_value_t = 3_600)]
    lease_seconds: i64,
    /// Maximum interval in seconds between checks for changed calibration inputs.
    #[arg(long, default_value_t = 604_800, value_parser = clap::value_parser!(i64).range(1..=604_800))]
    calibration_interval: i64,
    /// Drain ready jobs once instead of polling.
    #[arg(long)]
    once: bool,
    /// Administrative fixed-state certification; requires --lane fit --once.
    #[arg(long, requires = "once")]
    native_endpoint: Option<PathBuf>,
    /// Threads of one hierarchical fit; defaults to the available parallelism.
    #[arg(long, env = "LOOKLAB_FIT_THREADS")]
    fit_threads: Option<NonZeroUsize>,
    /// Re-anchor this subject's firmware reference by the documented rule, then exit
    /// (docs/02 §4.2). Names the realization as `<body>@<epoch>:<sim>`.
    #[arg(long, requires = "reason", value_parser = parse_realization)]
    reanchor_firmware: Option<looklab_schema::BodyRealizationId>,
    /// The moderator's reason for --reanchor-firmware.
    #[arg(long, requires = "reanchor_firmware")]
    reason: Option<String>,
}

fn parse_realization(text: &str) -> Result<looklab_schema::BodyRealizationId, String> {
    let invalid = || format!("{text} is not <body>@<epoch>:<sim>");
    let (body, rest) = text.split_once('@').ok_or_else(invalid)?;
    let (epoch, sim) = rest.split_once(':').ok_or_else(invalid)?;
    Ok(looklab_schema::BodyRealizationId {
        body: looklab_schema::BodyId::new(body).map_err(|error| error.to_string())?,
        epoch: looklab_schema::ControlEpochId::new(epoch.parse().map_err(|_| invalid())?),
        native_sim: looklab_schema::SimKey::new(sim).map_err(|error| error.to_string())?,
    })
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .init();
    let args = Args::parse();
    if args.native_endpoint.is_some() && args.lane != Lane::Fit {
        anyhow::bail!("--native-endpoint requires --lane fit --once");
    }
    let mut config = WorkerConfig::new(args.db, args.blobs);
    config.lane = args.lane;
    config.data = args.data;
    config.manuals = args.manuals;
    config.snapshot_dir = args.snapshot_dir;
    config.site = args.site;
    config.transforms = args.transforms;
    config.seed = args.seed;
    config.lease_seconds = args.lease_seconds;
    config.calibration_interval = args.calibration_interval;
    if let Some(threads) = args.fit_threads {
        config.fit_threads = looklab_fit::FitThreads::new(threads);
    }
    let certify_endpoint = args.native_endpoint.is_some();
    config.native_endpoint = args.native_endpoint;
    let worker = Worker::open(config).await?;
    if let (Some(realization), Some(reason)) = (&args.reanchor_firmware, &args.reason) {
        let reference = looklab_worker::model_fit::moderator_reanchor_firmware(
            worker.pool(),
            worker.config(),
            realization,
            "cli",
            reason,
        )
        .await
        .context("re-anchoring the firmware reference")?;
        println!("firmware reference is now {}", reference.as_str());
        return Ok(());
    }
    schedule_startup(&worker).await?;
    if args.once {
        if certify_endpoint {
            let completed = usize::from(worker.run_once().await?.is_some());
            anyhow::ensure!(completed == 1, "no ready refit job for native endpoint");
            println!("completed {completed} job(s)");
        } else {
            let completed = worker.run_until_idle().await?;
            println!("completed {completed} job(s)");
        }
        Ok(())
    } else {
        worker
            .run_until(shutdown_signal())
            .await
            .context("worker loop")
    }
}

/// Publishes a missing catalog, a catalog without manuals, a requested publication,
/// and keeps pending jobs in the table.
async fn schedule_startup(worker: &Worker) -> anyhow::Result<()> {
    let now = clock::now_unix();
    let lane = worker.config().lane;
    if worker.config().native_endpoint.is_none()
        && lane.includes(&JobKind::NightlyRefit)
        && jobs::nightly_due(worker.pool(), now, worker.config().nightly_interval).await?
    {
        worker
            .enqueue(&JobPayload::NightlyRefit { bodies: Vec::new() }, now)
            .await?;
    }
    if lane.includes(&JobKind::PublishSite) {
        jobs::enqueue_pending_publication(worker.pool(), now).await?;
    }
    if lane.includes(&JobKind::BlobGc) {
        jobs::enqueue_if_idle(
            worker.pool(),
            &JobPayload::BlobGc {
                contribution_id: None,
            },
            now,
        )
        .await?;
    }
    if lane.includes(&JobKind::PublishSite) {
        let index = worker.config().site.join("data/index.json");
        let catalog = &worker.config().manuals;
        let catalog_present = catalog.is_dir() || catalog.is_file();
        if !index.is_file() || (catalog_present && !published_index_has_manuals(&index)) {
            jobs::request_publish(worker.pool(), now).await?;
        }
    }
    Ok(())
}

fn published_index_has_manuals(path: &std::path::Path) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<looklab_publish::SiteIndex>(&bytes).ok())
        .is_some_and(|index| !index.manuals.is_empty())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutdown requested; finishing the current job");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_endpoint_requires_once() {
        let error = Args::try_parse_from([
            "looklab-worker",
            "--db",
            "private.sqlite3",
            "--blobs",
            "private-blobs",
            "--lane",
            "fit",
            "--native-endpoint",
            "endpoint.json",
        ])
        .expect_err("endpoint without one-shot execution");
        assert_eq!(
            error.kind(),
            clap::error::ErrorKind::MissingRequiredArgument
        );
    }
}
