// SPDX-License-Identifier: AGPL-3.0-or-later
use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::Parser;
use looklab_fit::FitThreads;
use looklab_schema::LookId;
use looklab_worker::{WorkerConfig, model_fit::replay_conditional_members};

#[derive(Parser)]
struct Args {
    run_dir: PathBuf,
    #[arg(long)]
    db: Option<PathBuf>,
    #[arg(long, value_parser = |value: &str| LookId::new(value).map_err(|error| error.to_string()))]
    family: Option<LookId>,
    #[arg(long, default_value = "2")]
    fit_threads: NonZeroUsize,
    #[arg(long)]
    sweep_budget: Option<f64>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    let mut config = WorkerConfig::new(
        args.db
            .unwrap_or_else(|| args.run_dir.join("source.sqlite3")),
        args.run_dir.join("blobs"),
    );
    config.data = args.run_dir.join("data");
    config.manuals = config.data.join("manuals");
    config.transforms = config.data.join("transforms");
    config.snapshot_dir = args.run_dir.join("community");
    config.fit_threads = FitThreads::new(args.fit_threads);
    config.sweep_budget = args.sweep_budget;
    replay_conditional_members(&config, args.family.as_ref(), |result| {
        println!(
            "{}",
            serde_json::to_string(&result).expect("serializable replay report")
        );
    })
    .await?;
    Ok(())
}
