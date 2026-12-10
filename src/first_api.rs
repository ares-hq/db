use anyhow::{Result, anyhow};
use futures::{StreamExt, future::join_all, stream};
use model::prelude::{Alliance, Event, Match, Team};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tokio::sync::Semaphore;

use model::first::{
    ApiClient, ApiParams, EventCode, EventsResponse, Level, MatchInfo, MatchScore, MatchesResponse,
    ScoresResponse, TeamInfo, TeamsResponse, alliance_teams,
};

use crate::matches::MatchRow;
use crate::opr::{self, Opr};
use crate::progress::{Phase, Progress};
use crate::year_adapters::adapter_for_year;

pub struct FirstApi {
    client: ApiClient,
}

pub struct SeasonBatch {
    pub teams: HashMap<u32, Team>,
    pub matches: Vec<MatchRow>,
    attempted: HashSet<String>,
    pub failed_events: Vec<String>,
}

impl FirstApi {
    pub fn new(client: ApiClient) -> Self {
        Self { client }
    }

    /// Recompute one team's event estimates without touching global rankings.
    pub async fn audit_team(
        &self,
        year: i32,
        number: u32,
        previously_attended: &[String],
    ) -> Result<Option<f64>> {
        let params = ApiParams::new(vec![year.to_string(), "events".into()])
            .with_query("teamNumber", number.to_string());
        let response: EventsResponse = self.client.get(&params).await?;
        // A team schedule is small. Fail closed if the upstream ignored the
        // filter instead of accidentally turning this into a global replay.
        if response.events.len() > 64 {
            return Err(anyhow!("team-filtered FIRST schedule exceeded 64 events"));
        }
        let today = chrono::Utc::now().date_naive();
        let required: BTreeSet<_> = previously_attended
            .iter()
            .map(|code| code.to_ascii_uppercase())
            .collect();
        let mut known = BTreeSet::new();
        let mut started = Vec::new();
        for event in response.events {
            let code = event
                .code
                .ok_or_else(|| anyhow!("team-filtered FIRST event has no usable code"))?
                .into_string()
                .to_ascii_uppercase();
            if !known.insert(code.clone()) {
                return Err(anyhow!("duplicate FIRST event {code} for team {number}"));
            }
            if !event.type_name.has_matches() {
                if required.contains(&code) {
                    return Err(anyhow!("stored event {code} is not a competition in FIRST"));
                }
                tracing::info!(event = code, "Audit: non-competition event omitted");
                continue;
            }
            let start = event
                .date_start
                .ok_or_else(|| anyhow!("FIRST event {code} has no valid start date"))?;
            if start.date() > today {
                if required.contains(&code) {
                    return Err(anyhow!("stored event {code} is marked future in FIRST"));
                }
                tracing::info!(event = code, "Audit: future event omitted");
                continue;
            }
            started.push(code);
        }
        let omitted: Vec<_> = required.difference(&known).cloned().collect();
        if !omitted.is_empty() {
            return Err(anyhow!(
                "stored event(s) missing from team-filtered FIRST schedule: {}",
                omitted.join(", ")
            ));
        }
        started.sort_unstable();
        let (outcomes, failures) = self.solve_events(year, &started, None).await;
        if !failures.is_empty() {
            return Err(anyhow!("team coverage failed for: {}", failures.join(", ")));
        }
        let solves: BTreeMap<_, _> = outcomes.into_iter().collect();
        let mut best: Option<f64> = None;
        for event in &started {
            let Some((estimate, _)) = solves.get(event.as_str()) else {
                if required.contains(event) {
                    return Err(anyhow!("stored event {event} has no posted qualifiers"));
                }
                tracing::info!(event, "Audit: no posted qualifiers");
                continue;
            };
            let Some((_, [auto, teleop, ..])) = estimate.iter().find(|&(team, _)| team == number)
            else {
                if required.contains(event) {
                    return Err(anyhow!(
                        "stored event {event} has no valid solve for team {number}"
                    ));
                }
                tracing::info!(
                    event,
                    "Audit: no posted qualification estimate for this team"
                );
                continue;
            };
            let current = auto + teleop;
            if !current.is_finite() {
                return Err(anyhow!("non-finite OPR in {event} for team {number}"));
            }
            best = Some(best.map_or(current, |previous| previous.max(current)));
            tracing::info!(event, opr = current, "Audit: verified event estimate");
        }
        Ok(best)
    }

    pub async fn fetch_season_data(
        &self,
        year: i32,
        all_events: bool,
        mut progress: Option<&mut Progress>,
    ) -> Result<SeasonBatch> {
        let events = self.get_events(year, all_events).await?;
        tracing::info!("Processing {} events for season {}", events.len(), year);

        if let Some(reporter) = progress.as_deref_mut() {
            reporter.begin(Phase::Solving, events.len());
        }
        let (outcomes, failed_events) = self
            .solve_events(year, &events, progress.as_deref_mut())
            .await;
        if let Some(reporter) = progress {
            reporter.phase(Phase::Verifying);
        }
        let mut matches = Vec::new();
        let mut solved = Vec::with_capacity(outcomes.len());
        for (code, (opr, rows)) in outcomes {
            matches.extend(rows);
            solved.push((code, opr));
        }
        let attempted = events
            .iter()
            .map(|code| code.to_ascii_uppercase())
            .collect();

        if solved.is_empty() {
            return Ok(SeasonBatch {
                teams: HashMap::new(),
                matches,
                attempted,
                failed_events,
            });
        }

        let mut roster = self.fetch_team_roster(year).await?;
        tracing::info!(teams = roster.len(), "Fetched season team roster");

        let added = self.fetch_missing_teams(year, &solved, &mut roster).await;
        if added > 0 {
            tracing::info!(
                teams = added,
                "Fetched teams absent from the roster listing"
            );
        }

        Ok(SeasonBatch {
            teams: merge_events(&roster, &solved),
            matches,
            attempted,
            failed_events,
        })
    }

    /// Refresh only missing previously counted events of teams in this batch.
    /// Deduplicate requests and never retry failed events in the same run.
    pub async fn complete_team_event_histories(
        &self,
        year: i32,
        batch: &mut SeasonBatch,
        stored: &HashMap<u32, Team>,
        mut progress: Option<&mut Progress>,
    ) {
        let needed = missing_events(stored, &batch.teams, &batch.attempted);
        if needed.is_empty() {
            return;
        }
        if needed.len() > 256 {
            tracing::warn!(
                events = needed.len(),
                "Prior event replay cap exceeded; retaining teams without complete history"
            );
            return;
        }
        tracing::info!(
            events = needed.len(),
            year,
            "Refreshing prior event OPR for comparison"
        );
        if let Some(reporter) = progress.as_deref_mut() {
            reporter.begin(Phase::Prior, needed.len());
        }
        let (prior, _) = self
            .solve_events(year, &needed, progress.as_deref_mut())
            .await;
        if let Some(reporter) = progress {
            reporter.phase(Phase::Verifying);
        }
        let estimates: Vec<_> = prior
            .into_iter()
            .map(|(code, (opr, _))| (code, opr))
            .collect();

        // Use this run's roster information, but compare the old and current
        // solves separately; historical data should not replace recent metrics
        // before the actual OPR comparison. Ignore teams seen only in this
        // supplemental fetch (the normal full-season pass handles those).
        for (number, previous) in merge_events(&batch.teams, &estimates) {
            let Some(current) = batch.teams.get_mut(&number) else {
                continue;
            };
            let mut previous = previous;
            if previous.overall > current.overall {
                previous.add_events(std::mem::take(&mut current.events_attended));
                *current = previous;
            } else {
                current.add_events(previous.events_attended);
            }
        }
    }

    /// A score failure is irrelevant only if FIRST's independent event
    /// roster excludes the team. When that roster cannot be trusted, keep all
    /// candidate team figures at last known good rather than publishing guesses.
    pub async fn quarantine_failed_event_teams(&self, year: i32, batch: &mut SeasonBatch) {
        if batch.failed_events.is_empty() || batch.teams.is_empty() {
            return;
        }
        if batch.failed_events.len() > 64 {
            tracing::warn!("Too many failed events for bounded team checks; retaining stored OPR");
            batch.teams.clear();
            return;
        }

        let sem = Semaphore::new(8);
        let rosters = join_all(batch.failed_events.iter().map(|event| {
            let sem = &sem;
            async move {
                let _permit = sem.acquire().await.expect("private semaphore cannot close");
                (event, self.fetch_failed_event_roster(year, event).await)
            }
        }))
        .await;
        let mut blocked = HashSet::new();
        for (event, roster) in rosters {
            match roster {
                Ok(numbers) => blocked.extend(numbers),
                Err(err) => {
                    tracing::warn!(event, error=%err, "Failed event membership unavailable; retaining stored OPR");
                    batch.teams.clear();
                    return;
                }
            }
        }
        let previous_count = batch.teams.len();
        batch.teams.retain(|number, _| !blocked.contains(number));
        tracing::info!(
            teams = previous_count - batch.teams.len(),
            "Candidates held for unresolved events"
        );
    }

    async fn fetch_failed_event_roster(&self, year: i32, event: &str) -> Result<HashSet<u32>> {
        let mut numbers = HashSet::new();
        let mut total = None;
        for page in 1..=4 {
            let params = ApiParams::new(vec![year.to_string(), "teams".into()])
                .with_query("eventCode", event.to_owned())
                .with_query("page", page.to_string());
            let roster: TeamsResponse = self.client.get(&params).await?;
            let page_total = roster.page_total.unwrap_or(1);
            if !(1..=4).contains(&page_total)
                || total.is_some_and(|known| known != page_total)
                || roster.teams.is_empty()
            {
                return Err(anyhow!("unreliable roster pagination"));
            }
            total = Some(page_total);
            for team in roster.teams {
                let number = team
                    .team_number
                    .filter(|&number| number > 0)
                    .ok_or_else(|| anyhow!("missing team number in event roster"))?;
                if !numbers.insert(number) || numbers.len() > 256 {
                    return Err(anyhow!("duplicate or unexpectedly broad event roster"));
                }
            }
            if page == page_total {
                return Ok(numbers);
            }
        }
        Err(anyhow!("event roster coverage was incomplete"))
    }

    async fn solve_events<'a>(
        &self,
        year: i32,
        events: &'a [String],
        mut progress: Option<&mut Progress>,
    ) -> (Vec<(&'a str, (Opr, Vec<MatchRow>))>, Vec<String>) {
        let mut pending = stream::iter(events.iter().enumerate())
            .map(|(index, event_code)| async move {
                (
                    index,
                    event_code.as_str(),
                    Self::solve_event(&self.client, event_code, year).await,
                )
            })
            .buffer_unordered(16);
        let mut outcomes = Vec::with_capacity(events.len());
        while let Some(outcome) = pending.next().await {
            if let Some(reporter) = progress.as_deref_mut() {
                reporter.record(matches!(&outcome.2, Ok(Some(_))));
            }
            outcomes.push(outcome);
        }
        // Report in actual completion order but preserve the original result
        // order used by season aggregation, including equal-OPR tie handling.
        outcomes.sort_unstable_by_key(|entry| entry.0);
        let mut solved = Vec::with_capacity(outcomes.len());
        let mut failures = Vec::new();
        for (_, event_code, result) in outcomes {
            match result {
                Ok(Some(outcome)) => solved.push((event_code, outcome)),
                Ok(None) => {} // No started qualifications; nothing to score.
                Err(err) => {
                    tracing::warn!(event = event_code, error = %err, "Skipping event");
                    failures.push(event_code.to_owned());
                }
            }
        }
        (solved, failures)
    }

    async fn fetch_missing_teams(
        &self,
        year: i32,
        solved: &[(&str, Opr)],
        roster: &mut HashMap<u32, Team>,
    ) -> usize {
        let mut missing: Vec<u32> = solved
            .iter()
            .flat_map(|(_, opr)| opr.teams())
            .filter(|number| !roster.contains_key(number))
            .collect();
        missing.sort_unstable();
        missing.dedup();

        let sem = Semaphore::new(8);
        let fetched = join_all(missing.into_iter().map(|number| {
            let sem = &sem;
            async move {
                let _permit = sem.acquire().await.ok()?;
                match Self::fetch_team_info(&self.client, number, year).await {
                    Ok(team) => Some((number, team)),
                    Err(err) => {
                        tracing::warn!(team = number, error = %err, "Skipping unknown team");
                        None
                    }
                }
            }
        }))
        .await;

        let before = roster.len();
        roster.extend(fetched.into_iter().flatten());
        roster.len() - before
    }

    /// Paged 500 at a time.
    async fn fetch_team_roster(&self, year: i32) -> Result<HashMap<u32, Team>> {
        let first = self.fetch_team_page(year, 1).await?;
        let page_total = first.page_total.unwrap_or(1).max(1);

        let mut pages = vec![first];
        let sem = Semaphore::new(8);
        let rest = join_all((2..=page_total).map(|page| {
            let sem = &sem;
            async move {
                let _permit = sem.acquire().await.ok()?;
                match self.fetch_team_page(year, page).await {
                    Ok(v) => Some(v),
                    Err(err) => {
                        tracing::warn!(page, error = %err, "Skipping team roster page");
                        None
                    }
                }
            }
        }))
        .await;
        pages.extend(rest.into_iter().flatten());

        Ok(pages
            .iter()
            .flat_map(|p| p.teams.iter())
            .filter_map(team_from_info)
            .map(|team| (team.number, team))
            .collect())
    }

    async fn fetch_team_page(&self, year: i32, page: i64) -> Result<TeamsResponse> {
        let params = ApiParams::new(vec![year.to_string(), "teams".to_owned()])
            .with_query("page", page.to_string());
        self.client.get(&params).await
    }

    async fn get_events(&self, year: i32, all_events: bool) -> Result<Vec<String>> {
        let params = ApiParams::new(vec![year.to_string(), "events".to_owned()]);
        let resp: EventsResponse = self.client.get(&params).await?;

        let today = chrono::Utc::now().date_naive();
        let from = if all_events {
            chrono::NaiveDate::MIN
        } else {
            today - chrono::Duration::days(7)
        };
        Ok(resp
            .events
            .into_iter()
            .filter(|e| e.type_name.has_matches())
            .filter(|e| started_between(e.date_start, from, today))
            .filter_map(|e| e.code.map(EventCode::into_string))
            .collect())
    }

    async fn solve_event(
        client: &ApiClient,
        event_code: &str,
        year: i32,
    ) -> Result<Option<(Opr, Vec<MatchRow>)>> {
        let (matches_raw, scores_raw) = tokio::try_join!(
            Self::fetch_event_matches(client, event_code, year),
            Self::fetch_event_scores(client, event_code, year),
        )?;

        let (qualified, scores_by_number) = aligned_qualifiers(&matches_raw, &scores_raw, year)?;
        if qualified.is_empty() {
            return Ok(None);
        }

        let adapter = adapter_for_year(year);
        let mut event = Event::new(event_code);

        for match_info in qualified {
            let score = scores_by_number[&match_info.match_number];

            let (red_endgame, blue_endgame) = adapter.endgame_points(score);
            let (red_penalty, blue_penalty) = adapter.penalties(score);
            let (red_teams, blue_teams) = alliance_teams(&match_info.teams);

            // The final score carries the opponent's fouls; its teleop share carries endgame.
            event.add_match(Match::new(
                Alliance {
                    teams: red_teams,
                    auto: match_info.score_red_auto as f64,
                    teleop: (match_info.score_red_final
                        - match_info.score_red_auto
                        - match_info.score_blue_foul
                        - red_endgame as i64) as f64,
                    endgame: red_endgame as f64,
                    penalties: red_penalty as f64,
                },
                Alliance {
                    teams: blue_teams,
                    auto: match_info.score_blue_auto as f64,
                    teleop: (match_info.score_blue_final
                        - match_info.score_blue_auto
                        - match_info.score_red_foul
                        - blue_endgame as i64) as f64,
                    endgame: blue_endgame as f64,
                    penalties: blue_penalty as f64,
                },
            ));
        }

        if lacks_endgame(&event) {
            tracing::warn!(
                event = event_code,
                year,
                "No endgame points in any match; the season's score fields may have changed"
            );
        }

        let legacy_match_feed = year < 2026 && !matches_raw.iter().any(is_posted);
        let matches = matches_raw
            .iter()
            .filter(|m| is_posted(m) || legacy_match_feed)
            .flat_map(|m| MatchRow::rows_for(event_code, m))
            .collect();

        Ok(Some((opr::solve(&event)?, matches)))
    }

    async fn fetch_event_matches(
        client: &ApiClient,
        event_code: &str,
        year: i32,
    ) -> Result<Vec<MatchInfo>> {
        let params = ApiParams::new(vec![
            year.to_string(),
            "matches".to_owned(),
            event_code.to_owned(),
        ]);
        let resp: MatchesResponse = client.get(&params).await?;
        Ok(resp.matches)
    }

    async fn fetch_event_scores(
        client: &ApiClient,
        event_code: &str,
        year: i32,
    ) -> Result<Vec<MatchScore>> {
        let params = ApiParams::new(vec![
            year.to_string(),
            "scores".to_owned(),
            event_code.to_owned(),
            "qual".to_owned(),
        ]);
        let resp: ScoresResponse = client.get(&params).await?;
        Ok(resp.match_scores)
    }

    async fn fetch_team_info(client: &ApiClient, team_number: u32, year: i32) -> Result<Team> {
        let params = ApiParams::new(vec![year.to_string(), "teams".to_owned()])
            .with_query("teamNumber", team_number.to_string());
        let resp: TeamsResponse = client.get(&params).await?;
        resp.teams
            .first()
            .and_then(team_from_info)
            .ok_or_else(|| anyhow!("team {team_number} not found for season {year}"))
    }
}

fn is_posted(m: &MatchInfo) -> bool {
    m.is_scored()
        && m.post_result_time
            .as_deref()
            .is_some_and(|stamp| !stamp.trim().is_empty())
}

/// During live ingestion, started-but-unposted matches are not results.
/// Refuse the entire event when the independent feeds disagree on posted
/// qualification IDs; a smaller partial join must not overwrite our rankings.
fn aligned_qualifiers<'a>(
    matches: &'a [MatchInfo],
    scores: &'a [MatchScore],
    year: i32,
) -> Result<(Vec<&'a MatchInfo>, HashMap<i64, &'a MatchScore>)> {
    let qualifiers: Vec<_> = matches
        .iter()
        .filter(|m| m.tournament_level == Level::Qualification)
        .collect();
    // Older feeds can omit posting timestamps entirely. Only use the historical
    // played-match fallback with evidence from *both* feeds and exact coverage
    // of all started qualifiers; never fall back on a partially stamped feed.
    let legacy = year < 2026 && !scores.is_empty() && !qualifiers.iter().any(|m| is_posted(m));
    let eligible: Vec<_> = qualifiers
        .into_iter()
        .filter(|m| is_posted(m) || (legacy && m.actual_start_time.is_some()))
        .collect();
    let mut identified = HashMap::with_capacity(scores.len());
    for score in scores {
        let id = score
            .match_number
            .filter(|&id| id > 0)
            .ok_or_else(|| anyhow!("qualification score has no usable match ID"))?;
        if identified.insert(id, score).is_some() {
            return Err(anyhow!("duplicate qualified score ID {id}"));
        }
    }
    let match_ids: HashSet<_> = eligible.iter().map(|m| m.match_number).collect();
    if match_ids.len() != eligible.len() {
        return Err(anyhow!("duplicate posted qualification ID"));
    }
    if match_ids != identified.keys().copied().collect() {
        return Err(anyhow!(
            "posted qualification IDs and score details disagree"
        ));
    }
    Ok((eligible, identified))
}

fn missing_events(
    stored: &HashMap<u32, Team>,
    fetched: &HashMap<u32, Team>,
    attempted: &HashSet<String>,
) -> Vec<String> {
    fetched
        .keys()
        .filter_map(|number| stored.get(number).map(|previous| &previous.events_attended))
        .flatten()
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 32
                && code
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
        .map(|code| code.to_ascii_uppercase())
        .filter(|code| !attempted.contains(code))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn lacks_endgame(event: &Event) -> bool {
    event
        .matches
        .iter()
        .flat_map(Match::alliances)
        .all(|a| a.endgame == 0.0)
}

fn started_between(
    date_start: Option<chrono::NaiveDateTime>,
    from: chrono::NaiveDate,
    to: chrono::NaiveDate,
) -> bool {
    date_start.is_some_and(|start| (from..=to).contains(&start.date()))
}

fn merge_events(roster: &HashMap<u32, Team>, solved: &[(&str, Opr)]) -> HashMap<u32, Team> {
    let mut all_teams: HashMap<u32, Team> = HashMap::new();

    for (event_code, opr) in solved {
        for (number, [auto, teleop, endgame, penalties]) in opr.iter() {
            let Some(base) = roster.get(&number) else {
                continue;
            };

            let mut team = base.clone();
            team.auto = auto;
            team.teleop = teleop;
            team.endgame = endgame;
            team.penalties = penalties;
            team.recompute_overall();
            team.add_events([(*event_code).to_owned()]);

            match all_teams.entry(number) {
                Entry::Occupied(mut slot) => {
                    let existing = slot.get_mut();
                    if team.overall > existing.overall {
                        let events = std::mem::take(&mut existing.events_attended);
                        *existing = team;
                        existing.add_events(events);
                    } else {
                        existing.add_events(team.events_attended);
                    }
                }
                Entry::Vacant(slot) => {
                    slot.insert(team);
                }
            }
        }
    }

    all_teams
}

fn team_from_info(team: &TeamInfo) -> Option<Team> {
    let unknown = |value: &Option<String>| value.clone().unwrap_or_else(|| "Unknown".to_owned());

    Some(Team {
        number: team.team_number?,
        name: unknown(&team.name_short),
        sponsors: unknown(&team.name_full)
            .replace("/", ", ")
            .replace("&", ", "),
        location: format!(
            "{}, {}, {}",
            unknown(&team.city),
            unknown(&team.state_prov),
            unknown(&team.country)
        ),
        founded: team.rookie_year,
        website: team.website.clone(),
        ..Default::default()
    })
}

#[cfg(test)]
mod event_filter_tests {
    use super::*;

    fn day(s: &str) -> chrono::NaiveDate {
        chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap()
    }

    fn started(date: Option<&str>) -> bool {
        let start = date.and_then(|d| d.parse().ok());
        started_between(start, day("2026-01-10"), day("2026-01-17"))
    }

    #[test]
    fn an_event_on_either_bound_is_kept() {
        assert!(started(Some("2026-01-10T00:00:00")));
        assert!(started(Some("2026-01-17T00:00:00")));
    }

    #[test]
    fn an_event_outside_the_window_is_dropped() {
        assert!(!started(Some("2026-01-09T00:00:00")));
        assert!(!started(Some("2026-01-18T00:00:00")));
    }

    #[test]
    fn an_undated_or_unparseable_event_is_dropped() {
        assert!(!started(None));
        assert!(!started(Some("soon")));
    }
}

#[cfg(test)]
mod endgame_tests {
    use super::*;

    fn event(endgame: f64) -> Event {
        let mut event = Event::new("USAZTUQ");
        let red = Alliance {
            endgame,
            ..Alliance::new([1, 2])
        };
        event.add_match(Match::new(red, Alliance::new([3, 4])));
        event
    }

    #[test]
    fn an_event_without_any_endgame_points_is_flagged() {
        assert!(lacks_endgame(&event(0.0)));
        assert!(!lacks_endgame(&event(15.0)));
    }
}

#[cfg(test)]
mod merge_tests {
    use super::*;

    fn roster(numbers: &[u32]) -> HashMap<u32, Team> {
        numbers
            .iter()
            .map(|&n| (n, Team::new(n, format!("Team {n}"))))
            .collect()
    }

    fn opr(teams: &[u32], scores: &[f64]) -> Opr {
        Opr(teams
            .iter()
            .zip(scores)
            .map(|(&t, &s)| (t, [s; 4]))
            .collect())
    }

    #[test]
    fn scores_land_on_the_roster_team() {
        let merged = merge_events(&roster(&[1]), &[("TXHOU", opr(&[1], &[12.5]))]);

        let team = &merged[&1];
        assert_eq!(team.name, "Team 1");
        assert_eq!(team.auto, 12.5);
        assert_eq!(team.penalties, 12.5);
        assert_eq!(team.overall, 25.0, "overall is auto + teleop only");
        assert_eq!(team.events_attended, vec!["TXHOU"]);
    }

    #[test]
    fn the_strongest_event_supplies_the_season_figures() {
        let merged = merge_events(
            &roster(&[1]),
            &[
                ("WEAK", opr(&[1], &[5.0])),
                ("STRONG", opr(&[1], &[50.0])),
                ("MID", opr(&[1], &[20.0])),
            ],
        );

        assert_eq!(merged[&1].auto, 50.0);
    }

    #[test]
    fn every_event_is_recorded_whichever_one_wins() {
        let merged = merge_events(
            &roster(&[1]),
            &[("WEAK", opr(&[1], &[5.0])), ("STRONG", opr(&[1], &[50.0]))],
        );

        assert_eq!(merged[&1].events_attended, vec!["STRONG", "WEAK"]);
    }

    #[test]
    fn events_survive_when_a_later_event_is_weaker() {
        let merged = merge_events(
            &roster(&[1]),
            &[("STRONG", opr(&[1], &[50.0])), ("WEAK", opr(&[1], &[5.0]))],
        );

        assert_eq!(merged[&1].auto, 50.0);
        assert_eq!(merged[&1].events_attended, vec!["STRONG", "WEAK"]);
    }

    #[test]
    fn a_team_missing_from_the_roster_is_skipped() {
        let merged = merge_events(&roster(&[1]), &[("TXHOU", opr(&[1, 99], &[10.0, 20.0]))]);

        assert!(merged.contains_key(&1));
        assert!(
            !merged.contains_key(&99),
            "invented a team with no metadata"
        );
    }

    #[test]
    fn negative_opr_still_merges() {
        let merged = merge_events(&roster(&[1]), &[("TXHOU", opr(&[1], &[-8.25]))]);
        assert_eq!(merged[&1].auto, -8.25);
        assert_eq!(merged[&1].overall, -16.5);
    }

    #[test]
    fn a_team_keeps_its_roster_metadata_through_the_merge() {
        let mut base = roster(&[1]);
        base.get_mut(&1).unwrap().location = "Houston, TX, USA".into();
        let merged = merge_events(&base, &[("TXHOU", opr(&[1], &[10.0]))]);
        assert_eq!(merged[&1].location, "Houston, TX, USA");
    }
}

#[cfg(test)]
mod qualification_alignment_tests {
    use super::*;
    use serde_json::json;

    fn qualifier(id: i64, posted: bool, started: bool) -> MatchInfo {
        serde_json::from_value(json!({
            "matchNumber": id,
            "tournamentLevel": "QUALIFICATION",
            "actualStartTime": started.then_some("2026-11-15T09:50:00"),
            "postResultTime": posted.then_some("2026-11-15T09:53:46"),
            "scoreRedFinal": 0,
            "scoreBlueFinal": 0,
        }))
        .unwrap()
    }

    fn scores(ids: &[i64]) -> Vec<MatchScore> {
        ids.iter()
            .map(|&id| serde_json::from_value(json!({"matchNumber":id})).unwrap())
            .collect()
    }

    #[test]
    fn in_progress_and_scheduled_qualifiers_are_excluded_but_posted_zero_is_valid() {
        let matches = [
            qualifier(1, true, true),
            qualifier(2, false, true),
            qualifier(3, false, false),
        ];
        let scores = scores(&[1]);
        let (eligible, _) = aligned_qualifiers(&matches, &scores, 2026).unwrap();
        assert_eq!(eligible.len(), 1);
        assert_eq!(eligible[0].score_red_final, 0);
        assert_eq!(eligible[0].score_blue_final, 0);
    }

    #[test]
    fn either_feed_omitting_a_posted_qualifier_is_an_error() {
        let matches = [qualifier(1, true, true), qualifier(2, true, true)];
        assert!(aligned_qualifiers(&matches, &scores(&[1]), 2026).is_err());
        assert!(aligned_qualifiers(&matches[..1], &scores(&[1, 2]), 2026).is_err());
        assert!(aligned_qualifiers(&matches[..1], &scores(&[1, 1]), 2026).is_err());
    }

    #[test]
    fn archived_timestampless_feeds_need_all_started_scores() {
        let matches = [
            qualifier(1, false, true),
            qualifier(2, false, true),
            qualifier(3, false, false),
        ];
        let both = scores(&[1, 2]);
        assert_eq!(
            aligned_qualifiers(&matches, &both, 2025).unwrap().0.len(),
            2
        );
        assert!(aligned_qualifiers(&matches, &scores(&[1]), 2025).is_err());
        assert!(aligned_qualifiers(&matches, &both, 2026).is_err());
    }
}
