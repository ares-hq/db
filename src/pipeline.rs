use anyhow::Result;
use model::first::ApiClient;
use model::prelude::current_season;

use crate::Args;
use crate::config::Config;
use crate::first_api::FirstApi;
use crate::processor::Processor;
use crate::status::{Phase, RunStatus};

pub async fn run(
    args: &Args,
    config: Config,
    first_url: &str,
    mut progress: Option<&mut RunStatus>,
) -> Result<()> {
    let result = pass(args, config, first_url, progress.as_deref_mut()).await;
    if let Some(reporter) = progress {
        reporter.finish(result.is_ok()).await;
    }
    result
}

async fn pass(
    args: &Args,
    config: Config,
    first_url: &str,
    mut progress: Option<&mut RunStatus>,
) -> Result<()> {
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

    tracing::info!("Fetching season data for year {}", year);
    let mut batch = first_api
        .fetch_season_data(year, all_events, progress.as_deref_mut())
        .await?;
    tracing::info!(
        "Fetched {} teams, {} match rows",
        batch.teams.len(),
        batch.matches.len()
    );

    if batch.teams.is_empty() && batch.matches.is_empty() {
        tracing::info!("Nothing to update");
        return Ok(());
    }

    tracing::info!("Merging with the stored season");
    let stored = processor.stored().await?;
    first_api
        .quarantine_failed_event_teams(year, &mut batch)
        .await;
    first_api
        .complete_team_event_histories(year, &mut batch, &stored, progress.as_deref_mut())
        .await;
    let mut season = Processor::merge(&stored, batch.teams);
    tracing::info!(teams = season.len(), "Merge complete");

    if Processor::ranking_inputs_changed(&stored, &season) {
        Processor::rank(&mut season);
        tracing::info!("Rankings recomputed across stored and refreshed teams");
    }

    if args.dry_run {
        tracing::info!("Dry run complete; nothing written");
        return Ok(());
    }
    if let Some(reporter) = progress {
        reporter.phase(Phase::Publishing).await;
    }
    processor.upsert_changed(&stored, season).await?;
    processor.upsert_matches(&batch.matches).await?;
    tracing::info!("Pipeline complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::Job;
    use clap::Parser;
    use model::prelude::Supabase;
    use serde_json::{Value, json};
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        thread::{self, JoinHandle},
        time::Duration,
    };

    const TEAMS: [u32; 4] = [14584, 101, 102, 103];

    /// Local FIRST + Supabase stand-in; `held_roster` adds a failing USHELD event whose
    /// roster is that team, or unknown when `None`.
    struct Fixture {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
        status_writes: Arc<Mutex<Vec<Value>>>,
        stop: Arc<AtomicBool>,
        server: Option<JoinHandle<()>>,
    }

    impl Fixture {
        fn new(held_roster: Option<Option<u32>>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let status_writes = Arc::new(Mutex::new(Vec::new()));
            let (log, writes, halt) = (requests.clone(), status_writes.clone(), stop.clone());
            let server = thread::spawn(move || {
                while !halt.load(Ordering::Acquire) {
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
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((name, value)) = line.split_once(':')
                            && name.eq_ignore_ascii_case("content-length")
                        {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    log.lock().unwrap().push(format!("{method} {resource}"));
                    let (status, payload) = match (method, resource) {
                        ("GET", _) => payload_for(resource, query, held_roster),
                        ("POST", "/rest/v1/pipeline_runs") => {
                            let rows: Value = serde_json::from_slice(&body).unwrap();
                            writes.lock().unwrap().push(rows[0].clone());
                            ("201 Created", json!([]))
                        }
                        _ => ("405 Method Not Allowed", json!({})),
                    };
                    let body = payload.to_string();
                    // A client may hang up when a sibling request fails first.
                    let _ = write!(
                        socket,
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
            Self {
                base_url,
                requests,
                status_writes,
                stop,
                server: Some(server),
            }
        }

        fn config(&self) -> Config {
            Config {
                supabase_url: self.base_url.clone(),
                supabase_key: "fixture-secret".into(),
                first_username: "fixture-user".into(),
                first_password: "fixture-password".into(),
            }
        }

        fn first_url(&self) -> String {
            format!("{}/first/", self.base_url)
        }

        fn first_api(&self) -> FirstApi {
            let client = ApiClient::new(
                &self.first_url(),
                "fixture-user".into(),
                "fixture-password".into(),
            )
            .unwrap();
            FirstApi::new(client)
        }

        fn requests(&self) -> Vec<String> {
            self.requests.lock().unwrap().clone()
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
        held_roster: Option<Option<u32>>,
    ) -> (&'static str, Value) {
        let fixture = match resource {
            "/first/2026/events" => {
                let mut events = vec![
                    json!({"code":"USAZTUQ","typeName":"Qualifier","dateStart":"2026-09-01T00:00:00"}),
                ];
                if held_roster.is_some() {
                    events.push(json!({"code":"USHELD","typeName":"Qualifier","dateStart":"2026-09-02T00:00:00"}));
                }
                json!({"events":events})
            }
            "/first/2026/teams" if query == "eventCode=USHELD&page=1" => match held_roster {
                Some(Some(team)) => json!({"pageTotal":1,"teams":[{"teamNumber":team}]}),
                _ => return ("404 Not Found", json!({})),
            },
            "/first/2026/teams" => {
                json!({"teams":TEAMS.map(|t| json!({"teamNumber":t,"nameShort":t.to_string()}))})
            }
            "/first/2026/matches/USAZTUQ" => {
                let stations = ["Red1", "Red2", "Blue1", "Blue2"];
                let rows = [([0, 1, 2, 3], 50, 90), ([0, 2, 1, 3], 60, 80), ([0, 3, 1, 2], 70, 70)]
                    .into_iter()
                    .enumerate()
                    .map(|(i, (order, red, blue))| {
                        let roster: Vec<_> = order
                            .into_iter()
                            .zip(stations)
                            .map(|(id, s)| json!({"teamNumber":TEAMS[id],"station":s}))
                            .collect();
                        json!({
                            "tournamentLevel":"QUALIFICATION", "matchNumber": i + 1,
                            "actualStartTime":"2026-09-01T12:00:00", "postResultTime":"2026-09-01T12:03:00",
                            "scoreRedAuto":red, "scoreRedFinal":red, "scoreBlueAuto":blue, "scoreBlueFinal":blue,
                            "teams":roster
                        })
                    })
                    .chain([json!({"tournamentLevel":"QUALIFICATION","matchNumber":4,"actualStartTime":"2026-09-01T12:30:00"})])
                    .collect::<Vec<_>>();
                json!({"matches":rows})
            }
            "/first/2026/scores/USAZTUQ/qual" => {
                json!({"matchScores": (1..=3).map(|id| json!({"matchNumber":id})).collect::<Vec<_>>()})
            }
            "/rest/v1/season_2026" => {
                json!([{"teamNumber":14584,"teamName":"Pioneer 327","overallOPR":314.0,"autoOPR":314.0,"eventsAttended":["USAZTUQ"]}])
            }
            _ => return ("404 Not Found", json!({})),
        };
        ("200 OK", fixture)
    }

    fn args(cli: &[&str]) -> Args {
        Args::try_parse_from(["db"].iter().chain(cli)).unwrap()
    }

    #[tokio::test]
    async fn a_dry_run_only_reads() {
        let fixture = Fixture::new(None);
        let cli = args(&["--year", "2026", "--all-events", "--dry-run"]);
        run(&cli, fixture.config(), &fixture.first_url(), None)
            .await
            .unwrap();
        let requests = fixture.requests();
        assert!(requests.contains(&"GET /rest/v1/season_2026".into()));
        assert!(
            requests.iter().all(|r| r.starts_with("GET ")),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_started_but_unposted_match_is_not_published_as_zero() {
        let fixture = Fixture::new(None);
        let batch = fixture
            .first_api()
            .fetch_season_data(2026, true, None)
            .await
            .unwrap();
        assert!(batch.failed_events.is_empty(), "{:?}", batch.failed_events);
        assert_eq!(batch.matches.len(), 6);
    }

    #[tokio::test]
    async fn a_failed_event_holds_back_only_the_teams_on_its_roster() {
        for (roster, kept) in [(Some(14584), false), (Some(701), true), (None, false)] {
            let fixture = Fixture::new(Some(roster));
            let api = fixture.first_api();
            let mut batch = api.fetch_season_data(2026, true, None).await.unwrap();
            assert_eq!(batch.failed_events, ["USHELD"]);
            api.quarantine_failed_event_teams(2026, &mut batch).await;
            assert_eq!(batch.teams.contains_key(&14584), kept, "roster {roster:?}");
        }
    }

    #[tokio::test]
    async fn a_run_reports_its_progress_and_outcome() {
        let fixture = Fixture::new(Some(Some(701)));
        let client = Supabase::new(&fixture.base_url, "fixture-secret");
        let mut status = RunStatus::new(client, Job::Full, None);
        status.start().await;
        let cli = args(&["--year", "2026", "--all-events", "--dry-run"]);
        run(
            &cli,
            fixture.config(),
            &fixture.first_url(),
            Some(&mut status),
        )
        .await
        .unwrap();
        let writes = fixture.status_writes.lock().unwrap().clone();
        let first = &writes[0];
        assert_eq!(first["status"], "running");
        assert_eq!(first["job"], "full");
        let last = writes.last().unwrap();
        assert_eq!(last["status"], "succeeded");
        assert_eq!(last["phase"], "completed");
        assert_eq!(last["queued_at"], first["queued_at"]);
        assert_eq!(last["events_attempted"], 2);
        assert_eq!(last["events_total"], 2);
        assert_eq!(last["events_solved"], 1);
        assert_eq!(last["events_skipped"], 1);
        assert!(!last["finished_at"].is_null());
        assert!(!Value::Array(writes).to_string().contains("USHELD"));
    }
}
