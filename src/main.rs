mod config;
mod first_api;
mod matches;
mod opr;
mod processor;
mod progress;
mod utils;
mod year_adapters;

use anyhow::{Result, bail};
use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::first_api::FirstApi;
use crate::processor::Processor;
use crate::progress::{Phase, Progress};
use model::first::{self, ApiClient};
use model::prelude::current_season;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// Fetches a season from the FIRST API, solves per-team OPR, ranks every team and writes it
/// to Supabase.
#[derive(Parser)]
struct Args {
    /// Season; defaults to the current one, rolling over in August.
    #[arg(long)]
    year: Option<i32>,
    /// Whole schedule, not just the last week onward. Implied for past seasons.
    #[arg(long)]
    all_events: bool,

    /// Fetch and rank as usual, but perform no database writes.
    #[arg(long)]
    dry_run: bool,
    /// Abort unless a full season replay resolved every fetched and previously stored event.
    #[arg(long, requires = "all_events")]
    verify_full_season: bool,
    /// Log the existing and recomputed OPR for one team during a dry run.
    #[arg(long, requires = "dry_run")]
    audit_team: Option<u32>,
    /// Read and recompute only one team's events, without attempting any write.
    #[arg(long, requires = "dry_run", conflicts_with_all = ["all_events", "verify_full_season", "audit_team"])]
    audit_team_only: Option<u32>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env().add_directive(tracing::Level::INFO.into()))
        .init();

    tracing::info!("Starting ARES Database Pipeline");

    // Scoped ad hoc audits should not overwrite the scheduler's snapshot.
    let mut progress = if args.audit_team_only.is_none() {
        Progress::from_env()
    } else {
        None
    };
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(err) => {
            if let Some(reporter) = &mut progress {
                reporter.phase(Phase::Failed);
            }
            return Err(err);
        }
    };
    tracing::info!("Loaded configuration");

    run_pipeline(args, config, first::BASE_URL, progress.as_mut())
        .await
        .map(|_| ())
}

async fn run_pipeline(
    args: Args,
    config: Config,
    first_url: &str,
    mut progress: Option<&mut Progress>,
) -> Result<Option<f64>> {
    let result = pipeline(args, config, first_url, progress.as_deref_mut()).await;
    if let Some(reporter) = progress {
        reporter.phase(if result.is_ok() {
            Phase::Completed
        } else {
            Phase::Failed
        });
    }
    result
}

async fn pipeline(
    args: Args,
    config: Config,
    first_url: &str,
    mut progress: Option<&mut Progress>,
) -> Result<Option<f64>> {
    let api_client = ApiClient::new(
        first_url,
        config.first_username.clone(),
        config.first_password.clone(),
    )?;
    tracing::info!("Initialized FIRST API client");

    let this_season = {
        use chrono::Datelike;
        let now = chrono::Utc::now();
        current_season(now.year(), now.month())
    };
    let year = args.year.unwrap_or(this_season);
    let all_events = args.all_events || year < this_season;

    let first_api = FirstApi::new(api_client);
    let processor = Processor::new(config, year);

    if let Some(number) = args.audit_team_only {
        if number == 0 {
            bail!("team number must be positive");
        }
        let stored = processor.stored_team(number).await?;
        let attended = stored
            .as_ref()
            .map_or(&[][..], |team| team.events_attended.as_slice());
        let latest = first_api.audit_team(year, number, attended).await?;
        tracing::info!(
            team = number, previous = ?stored.as_ref().map(|t| t.overall),
            recomputed = ?latest, "Scoped audit complete; no rows written"
        );
        return Ok(latest);
    }

    tracing::info!("Fetching season data for year {}", year);
    let mut batch = first_api
        .fetch_season_data(year, all_events, progress.as_deref_mut())
        .await?;
    tracing::info!(
        "Fetched {} teams, {} match rows",
        batch.teams.len(),
        batch.matches.len()
    );

    if args.verify_full_season && !batch.failed_events.is_empty() {
        bail!(
            "full-season coverage failed for: {}",
            batch.failed_events.join(", ")
        );
    }
    if batch.teams.is_empty() && batch.matches.is_empty() {
        if args.verify_full_season {
            bail!("no scored events found for full-season verification");
        }
        tracing::info!("Nothing to update");
        return Ok(None);
    }

    tracing::info!("Merging with the stored season");
    let stored = processor.stored().await?;
    if args.verify_full_season {
        let uncovered = Processor::uncovered_stored_teams(&stored, &batch.teams);
        if uncovered > 0 {
            bail!("full-season replay did not cover all stored events for {uncovered} teams");
        }
    } else {
        first_api
            .quarantine_failed_event_teams(year, &mut batch)
            .await;
        first_api
            .complete_team_event_histories(year, &mut batch, &stored, progress.as_deref_mut())
            .await;
    }
    let mut season = Processor::merge(&stored, batch.teams);
    tracing::info!(teams = season.len(), "Merge complete");

    if Processor::ranking_inputs_changed(&stored, &season) {
        Processor::rank(&mut season);
        tracing::info!("Rankings recomputed across stored and refreshed teams");
    }

    if args.dry_run {
        let audit_opr = args
            .audit_team
            .and_then(|number| season.get(&number).map(|t| t.overall));
        if let Some(number) = args.audit_team {
            let old = stored.get(&number);
            let latest = season.get(&number);
            tracing::info!(
                team = number,
                previous = ?old.map(|t| t.overall),
                recomputed = ?latest.map(|t| t.overall),
                events = ?latest.map(|t| &t.events_attended),
                "Audit result"
            );
        }
        tracing::info!("Dry run complete; no match or team rows written");
        return Ok(audit_opr);
    }
    if let Some(reporter) = progress {
        reporter.phase(Phase::Publishing);
    }
    processor.upsert_changed(&stored, season).await?;
    processor.upsert_matches(&batch.matches).await?;
    tracing::info!("Pipeline complete");
    Ok(None)
}

#[cfg(test)]
mod pipeline_tests {
    use super::*;
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
        time::Duration,
    };

    struct Fixture {
        base_url: String,
        methods: Arc<Mutex<Vec<String>>>,
        stop: Arc<AtomicBool>,
        server: Option<JoinHandle<()>>,
    }

    impl Fixture {
        fn new(omit_detail: bool) -> Self {
            Self::with_scope(omit_detail, None)
        }

        fn with_scope(omit_detail: bool, missing_attendance: Option<bool>) -> Self {
            Self::with_sources(omit_detail, missing_attendance, None)
        }

        fn with_sources(
            omit_detail: bool,
            missing_attendance: Option<bool>,
            failed_roster: Option<Option<u32>>,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let methods = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let methods_copy = methods.clone();
            let stop_copy = stop.clone();
            let server = thread::spawn(move || {
                while !stop_copy.load(Ordering::Acquire) {
                    let (mut socket, _) = match listener.accept() {
                        Ok(s) => s,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Err(err) => panic!("local mock accept: {err}"),
                    };
                    socket
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let mut reader = BufReader::new(&mut socket);
                    let mut request = String::new();
                    reader.read_line(&mut request).unwrap();
                    let mut pieces = request.split_whitespace();
                    let method = pieces.next().unwrap_or("");
                    let raw_path = pieces.next().unwrap_or("");
                    let (resource, query) = raw_path.split_once('?').unwrap_or((raw_path, ""));
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    methods_copy
                        .lock()
                        .unwrap()
                        .push(format!("{method} {resource}"));
                    let (status, payload) = if method != "GET" {
                        (
                            "405 Method Not Allowed",
                            json!({"error":"local test is read-only"}),
                        )
                    } else {
                        payload_for(
                            resource,
                            query,
                            omit_detail,
                            missing_attendance,
                            failed_roster,
                        )
                    };
                    let body = payload.to_string();
                    write!(socket, "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            });
            Self {
                base_url,
                methods,
                stop,
                server: Some(server),
            }
        }

        async fn run(&self, dry_run: bool) -> Result<Option<f64>> {
            let mut command = vec![
                "db",
                "--year",
                "2026",
                "--all-events",
                "--verify-full-season",
            ];
            if dry_run {
                command.extend(["--dry-run", "--audit-team", "19666"]);
            }
            let args = Args::try_parse_from(command).unwrap();
            let config = Config {
                supabase_url: self.base_url.clone(),
                supabase_key: "fixture-key".into(),
                first_username: "fixture-user".into(),
                first_password: "fixture-password".into(),
            };
            run_pipeline(args, config, &format!("{}/first/", self.base_url), None).await
        }

        async fn run_scope(&self) -> Result<Option<f64>> {
            let args = Args::try_parse_from([
                "db",
                "--year",
                "2026",
                "--dry-run",
                "--audit-team-only",
                "19666",
            ])
            .unwrap();
            let config = Config {
                supabase_url: self.base_url.clone(),
                supabase_key: "fixture-key".into(),
                first_username: "fixture-user".into(),
                first_password: "fixture-password".into(),
            };
            run_pipeline(args, config, &format!("{}/first/", self.base_url), None).await
        }

        async fn run_nightly_preview(&self) -> Result<Option<f64>> {
            let args = Args::try_parse_from([
                "db",
                "--year",
                "2026",
                "--all-events",
                "--dry-run",
                "--audit-team",
                "19666",
            ])
            .unwrap();
            let config = Config {
                supabase_url: self.base_url.clone(),
                supabase_key: "fixture-key".into(),
                first_username: "fixture-user".into(),
                first_password: "fixture-password".into(),
            };
            run_pipeline(args, config, &format!("{}/first/", self.base_url), None).await
        }

        fn requests(&self) -> Vec<String> {
            self.methods.lock().unwrap().clone()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.server.take().unwrap().join().unwrap();
        }
    }

    fn payload_for(
        resource: &str,
        query: &str,
        omit_detail: bool,
        missing_attendance: Option<bool>,
        failed_roster: Option<Option<u32>>,
    ) -> (&'static str, Value) {
        let teams = [19666_u32, 19859, 23854, 24068];
        let fixture = match resource {
            "/first/2026/events" => {
                let mut events = vec![
                    json!({"code":"CNSHQ2","typeName":"Qualifier","dateStart":"2026-09-01T00:00:00"}),
                ];
                if let Some(missing) = missing_attendance {
                    if query == "teamNumber=19666" {
                        if missing {
                            events.clear();
                        }
                        events.push(json!({"code":"CNGUQ1","typeName":"Qualifier","dateStart":"2099-12-31T00:00:00"}));
                        events.push(json!({"code":"CNEMPT","typeName":"Qualifier","dateStart":"2026-09-02T00:00:00"}));
                    } else {
                        events.push(json!({"code":"USFAIL","typeName":"Qualifier","dateStart":"2026-09-02T00:00:00"}));
                    }
                }
                if failed_roster.is_some() {
                    events.push(json!({"code":"USHELD","typeName":"Qualifier","dateStart":"2026-09-02T00:00:00"}));
                }
                json!({"events":events})
            }
            "/first/2026/teams" if query == "eventCode=USHELD&page=1" => match failed_roster {
                Some(Some(team)) => json!({"pageTotal":1,"teams":[{"teamNumber":team}]}),
                _ => return ("404 Not Found", json!({"error":"event roster unknown"})),
            },
            "/first/2026/teams" => {
                json!({"teams":teams.map(|t| json!({"teamNumber":t,"nameShort":t.to_string()}))})
            }
            "/first/2026/matches/CNSHQ2" => {
                let rows = [
                    ([0,1,2,3], 50, 90),
                    ([0,2,1,3], 60, 80),
                    ([0,3,1,2], 70, 70),
                ].into_iter().enumerate().map(|(i,(order,r,b))| {
                    let stations = ["Red1", "Red2", "Blue1", "Blue2"];
                    let roster: Vec<_> = order.into_iter().zip(stations).map(|(id,s)| json!({"teamNumber":teams[id],"station":s})).collect();
                    json!({
                        "tournamentLevel":"QUALIFICATION", "matchNumber": i+1,
                        "actualStartTime":"2026-09-01T12:00:00", "postResultTime":"2026-09-01T12:03:00",
                        "scoreRedAuto":r, "scoreRedFinal":r, "scoreBlueAuto":b, "scoreBlueFinal":b,
                        "teams":roster
                    })
                }).chain([json!({"tournamentLevel":"QUALIFICATION","matchNumber":4,"actualStartTime":"2026-09-01T12:30:00"})]).collect::<Vec<_>>();
                json!({"matches":rows})
            }
            "/first/2026/scores/CNSHQ2/qual" => {
                let count = if omit_detail { 2 } else { 3 };
                json!({"matchScores": (1..=count).map(|id| json!({"matchNumber":id})).collect::<Vec<_>>()})
            }
            "/first/2026/matches/CNEMPT" => json!({"matches":[]}),
            "/first/2026/scores/CNEMPT/qual" => json!({"matchScores":[]}),
            "/rest/v1/season_2026"
                if missing_attendance.is_some() && query != "teamNumber=eq.19666&limit=2" =>
            {
                return (
                    "400 Bad Request",
                    json!({"error":"scope must request a single stored team"}),
                );
            }
            "/rest/v1/season_2026" => {
                json!([{"teamNumber":19666,"teamName":"Forever Knight","overallOPR":314.0,"autoOPR":314.0,"eventsAttended":["CNSHQ2"]}])
            }
            _ => return ("404 Not Found", json!({})),
        };
        ("200 OK", fixture)
    }

    #[tokio::test]
    async fn complete_dry_run_recomputes_overall_without_any_database_writes() {
        let fixture = Fixture::new(false);
        let latest = fixture.run(true).await.unwrap().unwrap();
        assert!((latest - 20.0).abs() < 1e-8, "{latest}");
        let requests = fixture.requests();
        assert!(requests.contains(&"GET /rest/v1/season_2026".into()));
        assert!(
            requests.iter().all(|request| request.starts_with("GET ")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_started_but_unposted_match_is_not_published_as_zero() {
        let fixture = Fixture::new(false);
        let client = ApiClient::new(
            &format!("{}/first/", fixture.base_url),
            "fixture-user".into(),
            "fixture-password".into(),
        )
        .unwrap();
        let batch = FirstApi::new(client)
            .fetch_season_data(2026, true, None)
            .await
            .unwrap();
        assert!(batch.failed_events.is_empty(), "{:?}", batch.failed_events);
        assert_eq!(batch.matches.len(), 6);
    }

    #[tokio::test]
    async fn incomplete_replay_cannot_reach_a_database_write_even_in_write_mode() {
        let fixture = Fixture::new(true);
        let issue = fixture.run(false).await.unwrap_err().to_string();
        assert!(
            issue.contains("full-season coverage failed for: CNSHQ2"),
            "{issue}"
        );
        let requests = fixture.requests();
        assert!(
            requests
                .iter()
                .all(|request| request.starts_with("GET /first/")),
            "{requests:?}"
        );
    }
    #[tokio::test]
    async fn scoped_team_audit_skips_unrelated_failed_future_and_empty_events() {
        let fixture = Fixture::with_scope(false, Some(false));
        let current = fixture.run_scope().await.unwrap().unwrap();
        assert!((current - 20.0).abs() < 1e-8, "{current}");
        let requests = fixture.requests();
        assert!(requests.contains(&"GET /first/2026/matches/CNEMPT".into()));
        assert!(
            !requests
                .iter()
                .any(|r| r.contains("USFAIL") || r.contains("CNGUQ1"))
        );
        assert!(
            requests.iter().all(|r| r.starts_with("GET ")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn scoped_audit_refuses_a_missing_previously_attended_event() {
        let fixture = Fixture::with_scope(false, Some(true));
        let err = fixture.run_scope().await.unwrap_err().to_string();
        assert!(
            err.contains("stored event(s) missing from team-filtered FIRST schedule: CNSHQ2"),
            "{err}"
        );
        assert_eq!(fixture.requests().len(), 2);
    }

    #[tokio::test]
    async fn scoped_audit_refuses_misaligned_qualifications_at_a_target_event() {
        let fixture = Fixture::with_scope(true, Some(false));
        let err = fixture.run_scope().await.unwrap_err().to_string();
        assert!(err.contains("team coverage failed for: CNSHQ2"), "{err}");
        assert!(fixture.requests().iter().all(|r| r.starts_with("GET ")));
    }

    #[test]
    fn scoped_flags_require_dry_run_and_reject_write_and_full_replay_modes() {
        assert!(Args::try_parse_from(["db", "--audit-team-only", "19666"]).is_err());
        assert!(
            Args::try_parse_from([
                "db",
                "--dry-run",
                "--audit-team-only",
                "19666",
                "--force-update"
            ])
            .is_err()
        );
        assert!(
            Args::try_parse_from([
                "db",
                "--dry-run",
                "--audit-team-only",
                "19666",
                "--all-events",
                "--verify-full-season"
            ])
            .is_err()
        );
    }
    #[tokio::test]
    async fn nightly_preview_handles_affected_unrelated_and_unmapped_failures() {
        for (failed_roster, expected) in [(Some(19666), 314.0), (Some(701), 20.0), (None, 314.0)] {
            let fixture = Fixture::with_sources(false, None, Some(failed_roster));
            let score = fixture.run_nightly_preview().await.unwrap().unwrap();
            assert!(
                (score - expected).abs() < 1e-8,
                "roster {failed_roster:?}: {score}"
            );
            let reqs = fixture.requests();
            assert!(
                reqs.contains(&"GET /first/2026/matches/USHELD".into()),
                "{reqs:?}"
            );
            assert!(reqs.iter().all(|r| r.starts_with("GET ")), "{reqs:?}");
        }
    }

    #[test]
    fn existing_scheduled_flags_remain_valid_without_a_force_bypass() {
        assert!(Args::try_parse_from(["db"]).is_ok());
        assert!(Args::try_parse_from(["db", "--all-events"]).is_ok());
        assert!(Args::try_parse_from(["db", "--all-events", "--force-update"]).is_err());
    }
    #[tokio::test]
    async fn progress_records_completed_and_skipped_loopback_events_on_success_and_failure() {
        for strict in [false, true] {
            let fixture = Fixture::with_sources(false, None, Some(Some(701)));
            let file = progress::tests::TestFile::new();
            let mut reporter = Progress::new(file.path.clone());
            let mut cli = vec!["db", "--year", "2026", "--all-events", "--dry-run"];
            if strict {
                cli.push("--verify-full-season");
            }
            let args = Args::try_parse_from(cli).unwrap();
            let config = Config {
                supabase_url: fixture.base_url.clone(),
                supabase_key: "fixture-secret".into(),
                first_username: "fixture-user".into(),
                first_password: "fixture-pass".into(),
            };
            let result = run_pipeline(
                args,
                config,
                &format!("{}/first/", fixture.base_url),
                Some(&mut reporter),
            )
            .await;
            assert_eq!(result.is_err(), strict);
            let snapshot = file.snapshot();
            assert_eq!(
                snapshot["phase"],
                if strict { "failed" } else { "completed" }
            );
            assert_eq!(snapshot["attempted"], 2);
            assert_eq!(snapshot["total"], 2);
            assert_eq!(snapshot["solved"], 1);
            assert_eq!(snapshot["skipped"], 1);
            assert_eq!(snapshot.as_object().unwrap().len(), 6);
            let serialized = snapshot.to_string();
            assert!(!serialized.contains("USHELD") && !serialized.contains("fixture-secret"));
            assert!(
                fixture
                    .requests()
                    .iter()
                    .all(|request| request.starts_with("GET "))
            );
        }
    }
}
