use chrono::{DateTime, SecondsFormat, Utc};
use clap::ValueEnum;
use model::prelude::Supabase;
use serde::Serialize;
use std::time::{Duration, Instant};

const TABLE: &str = "pipeline_runs";
const MIN_WRITE_INTERVAL: Duration = Duration::from_secs(2);
const RELEASE_TAG: Option<&str> = option_env!("ARES_RELEASE");
const RELEASE_COMMIT: Option<&str> = option_env!("ARES_COMMIT");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Job {
    Recent,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Waiting,
    Running,
    Succeeded,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Starting,
    Solving,
    Prior,
    Verifying,
    Publishing,
    Completed,
    Failed,
}

#[derive(Serialize)]
struct Run {
    job: Job,
    queued_at: String,
    status: State,
    phase: Phase,
    started_at: Option<String>,
    finished_at: Option<String>,
    events_total: usize,
    events_attempted: usize,
    events_solved: usize,
    events_skipped: usize,
    release_tag: Option<&'static str>,
    release_commit: Option<&'static str>,
    installed_at: Option<String>,
}

/// One scheduled run's row in `pipeline_runs`, keyed by `(job, queued_at)`.
/// Write failures are logged once and never fail the run.
pub struct RunStatus {
    client: Supabase,
    run: Run,
    last_write: Instant,
    enabled: bool,
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

impl RunStatus {
    pub fn new(client: Supabase, job: Job, installed_at: Option<DateTime<Utc>>) -> Self {
        Self {
            client,
            run: Run {
                job,
                queued_at: stamp(Utc::now()),
                status: State::Waiting,
                phase: Phase::Starting,
                started_at: None,
                finished_at: None,
                events_total: 0,
                events_attempted: 0,
                events_solved: 0,
                events_skipped: 0,
                release_tag: RELEASE_TAG,
                release_commit: RELEASE_COMMIT,
                installed_at: installed_at.map(stamp),
            },
            last_write: Instant::now(),
            enabled: true,
        }
    }

    pub async fn waiting(&mut self) {
        self.run.status = State::Waiting;
        self.write().await;
    }

    pub async fn start(&mut self) {
        self.run.status = State::Running;
        self.run.started_at = Some(stamp(Utc::now()));
        self.write().await;
    }

    pub async fn begin(&mut self, phase: Phase, total: usize) {
        self.run.phase = phase;
        self.run.events_total = total;
        self.run.events_attempted = 0;
        self.run.events_solved = 0;
        self.run.events_skipped = 0;
        self.write().await;
    }

    pub async fn phase(&mut self, phase: Phase) {
        if self.run.phase != phase {
            self.run.phase = phase;
            self.write().await;
        }
    }

    pub async fn record(&mut self, solved: bool) {
        self.run.events_attempted += 1;
        if solved {
            self.run.events_solved += 1;
        } else {
            self.run.events_skipped += 1;
        }
        if self.run.events_attempted == self.run.events_total
            || self.last_write.elapsed() >= MIN_WRITE_INTERVAL
        {
            self.write().await;
        }
    }

    pub async fn finish(&mut self, succeeded: bool) {
        (self.run.status, self.run.phase) = if succeeded {
            (State::Succeeded, Phase::Completed)
        } else {
            (State::Failed, Phase::Failed)
        };
        self.run.finished_at = Some(stamp(Utc::now()));
        self.write().await;
    }

    async fn write(&mut self) {
        if !self.enabled {
            return;
        }
        let rows = std::slice::from_ref(&self.run);
        match self.client.upsert(TABLE, rows, Some("job,queued_at")).await {
            Ok(()) => self.last_write = Instant::now(),
            Err(err) => {
                tracing::warn!(error = %err, "Run status unavailable; continuing without it");
                self.enabled = false;
            }
        }
    }
}
