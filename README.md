# ARES — Database Pipeline

Fetches a season from the FIRST API, solves per-team OPR, ranks every team, and upserts to Supabase. One run is one pass: fetch, solve, write, exit. The Discord bot reads what this writes; table names are shared through [`model::tables`](https://github.com/ares-hq/model).

## Tables

| Table | Key | Contents |
|---|---|---|
| `season_<year>` | `teamNumber` | OPR by phase, ranks, metadata, events attended |
| `matches_<year>` | `matchcode` | Two rows per played match, one per alliance |

`matchcode` hashes match identity, never score, so a rescored match updates in place.

`overallOPR` is `auto + teleop`. Endgame and penalties rank on their own axes, penalties ascending. The highest
current event solve supplies the team’s season figures, not the highest
earlier snapshot at that event. A lower figure is published only when all
previously counted events were successfully re-solved. Recent-only runs
refresh deduplicated prior events within a bounded request budget. If a team's known event history is
incomplete, retain its previous metrics instead of promoting or demoting
it. Independently check FIRST event rosters when score feeds fail; only
unaffected teams can update. If a failed event cannot be mapped confidently
to teams, preserve the existing OPR table for that run. Qualifying scores
from independently successful events may still be ingested. The IDs of posted
qualification results must match the detailed score feed on live and replay
runs. Started but unposted matches do not block a live update; posted 0–0
results are real scores. A missing record on one feed rejects the event.
The same missing match on both feeds cannot be detected without comparing
against an independently retained list of prior posted matches.

## Run

```env
SUPABASE_URL=
SUPABASE_KEY=
FIRST_USERNAME=
FIRST_PASS=
```

```bash
cargo run --release --bin db -- --year 2025 --all-events
```

| Flag | Effect |
|---|---|
| `--year <YEAR>` | Season. Defaults to the current one, rolling over in August. |
| `--all-events` | Whole schedule, not just the last week onward. Implied for past seasons. |
| `--dry-run` | Read sources and calculate standings without writing any team or match rows. |
| `--verify-full-season` | Requires `--all-events`. Abort on an event fetch or solve failure, inconsistent posted qualification IDs, or incomplete coverage of a stored team's earlier events. |
| `--audit-team <NUMBER>` | With `--dry-run`, log the stored and recomputed season figure for one team. |
| `--audit-team-only <NUMBER>` | With `--dry-run`, read one team and its FIRST-filtered events only; no write path. |

### Auditing a single team

```bash
cargo run --release --bin db -- --year 2026 --dry-run --audit-team-only 19666
```

This audit cannot publish anything. It reads one stored team, checks its
team-filtered FIRST schedule, and reports the previous OPR and the best
available recomputed event estimate. It verifies every stored attendance
and rejects incomplete qualifications at any scoped competition. Future
and unscored events do not contribute. A scoped audit does not substitute
for a complete season repair.

### Read-only verification of an inflated season value

First point the job at staging credentials (or use a mock/read-only target)
and run:

```bash
cargo run --release --bin db -- --year 2026 --all-events --verify-full-season --dry-run --audit-team 19666
```

Verify the complete replay and review its standings against the official
qualification results. For the December 10, 2026 fixture, qualifier CNSHQ2
estimates team 19666 at 314.00 after 12 event matches and 178.85 after all
35; CNSHQ1 ends at 127.15 after 36. The expected season figure is 178.85.
If official results change, re-evaluate those expectations. Check posted
qualification counts independently: matching upstream payloads can still
both omit an event or match.

The normal scheduled job applies covered updates without manual SQL or
a force-update bypass. It uses the existing season/match upserts and
never deletes rows. An intentionally strict dry run is a separate
verification step and can fail even when a routine mixed run can safely
refresh unaffected teams.

`RUST_LOG=debug` turns up the logging.

## Scheduled runs

The regular runner uses no flags; the nightly runner uses `--all-events`.
Both share the same job lock so ranking runs do not overlap. CI checks
`dot-preview` and main; it does not deploy the job.

### Optional scheduler progress

When enabled, set `ARES_PROGRESS_FILE=/var/lib/ares/opr-progress.json` in
the two OPR job services. Keep using their shared job lock. The service user
must be able to write in `/var/lib/ares`; no permissions change is made by
the binary. The file is private (0600) and atomically replaced. Without the
variable, ingestion does not write telemetry. Telemetry failures log once and
don't affect data ingestion. Scoped team-only audits do not overwrite it.

Snapshots contain `phase`, `attempted`, `total`, `solved`, `skipped` and
`started_at` (UTC RFC 3339). A finished attempt either solved an event matrix
or was skipped (no scores, rejected inputs, or source/solver failure). During
`solving`, the denominator is the selected event list; optional `prior` starts
a new fixed denominator for older event lookups. `verifying`, `publishing`,
`completed` and `failed` retain the most recent pass's counts. This is actual
completed work, not a prediction or elapsed-time percentage. Abrupt process
termination can leave a stale snapshot: consumers must corroborate whether a
job is still running. No event codes, team details or credentials are written.

## Tests

```bash
cargo test -p db
```
