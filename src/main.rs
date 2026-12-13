mod config;
mod first_api;
mod matches;
mod opr;
mod pipeline;
mod processor;
mod status;
mod utils;
mod year_adapters;

use anyhow::Result;
use chrono::{DateTime, Utc};
use clap::Parser;
use std::fs::{File, TryLockError};
use std::path::Path;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::status::{Job, RunStatus};
use model::first;
use model::prelude::Supabase;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Fetches a season from the FIRST API, solves per-team OPR, ranks every team and writes it
/// to Supabase.
#[derive(Parser)]
pub struct Args {
    /// Season; defaults to the current one, rolling over in August.
    #[arg(long)]
    year: Option<i32>,
    /// Whole schedule, not just the last week onward. Implied for past seasons.
    #[arg(long)]
    all_events: bool,
    /// Fetch and rank as usual, but write nothing.
    #[arg(long)]
    dry_run: bool,
    /// Scheduled job to run as: takes the job lock and reports to `pipeline_runs`.
    #[arg(long, env = "ARES_JOB", value_enum)]
    job: Option<Job>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()))
        .init();

    tracing::info!("Starting ARES Database Pipeline");

    let config = Config::from_env()?;
    tracing::info!("Loaded configuration");

    let state_dir = std::env::var_os("STATE_DIRECTORY");
    let state_dir = state_dir.as_deref().map(Path::new);
    let mut status = args.job.map(|job| {
        let client = Supabase::new(&config.supabase_url, config.supabase_key.clone());
        RunStatus::new(client, job, state_dir.and_then(installed_at))
    });
    let _lock = match (&mut status, state_dir) {
        (Some(status), Some(dir)) => Some(job_lock(&dir.join("db.lock"), status).await?),
        _ => None,
    };
    if let Some(status) = &mut status {
        status.start().await;
    }

    pipeline::run(&args, config, first::BASE_URL, status.as_mut()).await
}

/// Held until dropped; both scheduled jobs share it so they never overlap.
async fn job_lock(path: &Path, status: &mut RunStatus) -> Result<File> {
    let file = File::options().create(true).append(true).open(path)?;
    match file.try_lock() {
        Ok(()) => return Ok(file),
        Err(TryLockError::WouldBlock) => {}
        Err(TryLockError::Error(err)) => return Err(err.into()),
    }
    tracing::info!("Waiting for the other pipeline run to finish");
    status.waiting().await;
    let file = tokio::task::spawn_blocking(move || file.lock().map(|()| file)).await??;
    Ok(file)
}

fn installed_at(state_dir: &Path) -> Option<DateTime<Utc>> {
    let modified = std::fs::metadata(state_dir.join("release"))
        .and_then(|m| m.modified())
        .ok()?;
    Some(modified.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn a_second_run_waits_for_the_job_lock() {
        let dir = std::env::temp_dir().join(format!("ares-lock-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("db.lock");
        let held = File::options()
            .create(true)
            .append(true)
            .open(&path)
            .unwrap();
        held.lock().unwrap();

        let status = || {
            RunStatus::new(
                Supabase::new("http://127.0.0.1:9", "unused"),
                Job::Recent,
                None,
            )
        };
        let waiter = tokio::spawn({
            let path = path.clone();
            async move { job_lock(&path, &mut status()).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!waiter.is_finished());

        drop(held);
        let lock = tokio::time::timeout(Duration::from_secs(5), waiter).await;
        assert!(lock.unwrap().unwrap().is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
