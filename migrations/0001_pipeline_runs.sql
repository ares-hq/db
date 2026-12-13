begin;

create table public.pipeline_runs (
  job text not null check (job in ('recent', 'full')),
  queued_at timestamptz not null,
  status text not null check (status in ('waiting', 'running', 'succeeded', 'failed')),
  phase text not null check (phase in ('starting', 'solving', 'prior', 'verifying', 'publishing', 'completed', 'failed')),
  started_at timestamptz,
  finished_at timestamptz,
  events_total integer not null default 0 check (events_total >= 0),
  events_attempted integer not null default 0 check (events_attempted between 0 and events_total),
  events_solved integer not null default 0 check (events_solved >= 0),
  events_skipped integer not null default 0 check (events_skipped >= 0),
  release_tag text check (release_tag ~ '^build-[0-9]{1,12}$'),
  release_commit text check (release_commit ~ '^[a-f0-9]{40}$'),
  installed_at timestamptz,
  primary key (job, queued_at),
  check (events_attempted = events_solved + events_skipped)
);

alter table public.pipeline_runs enable row level security;
revoke all on public.pipeline_runs from public, anon, authenticated;
grant select on public.pipeline_runs to anon, authenticated;
grant select, insert, update, delete on public.pipeline_runs to service_role;
create policy pipeline_runs_public_read on public.pipeline_runs for select to anon, authenticated using (true);

-- Systemd kills a run at its TimeoutStartSec (recent 20 min, full 60 min); past that, or a
-- missed schedule, the job is reported as unknown.
create view public.pipeline_status with (security_invoker = on) as
with jobs (job, timeout, overdue, next_run_at) as (
  values
    ('recent', interval '20 minutes', interval '1 hour',
     date_bin('15 minutes', now(), timestamptz '2000-01-01 00:00Z') + interval '15 minutes'),
    ('full', interval '60 minutes', interval '26 hours',
     date_trunc('day', now(), 'UTC') + interval '4 hours'
       + case when now() >= date_trunc('day', now(), 'UTC') + interval '4 hours' then interval '1 day' else interval '0' end)
),
latest as (
  select distinct on (job) * from public.pipeline_runs order by job, queued_at desc
),
last_finished as (
  select distinct on (job) job, status, finished_at
  from public.pipeline_runs where finished_at is not null order by job, queued_at desc
),
durations as (
  select job, round(percentile_cont(0.5) within group (order by seconds))::integer as expected_seconds
  from (
    select job, extract(epoch from finished_at - started_at) as seconds,
           row_number() over (partition by job order by queued_at desc) as n
    from public.pipeline_runs where status = 'succeeded'
  ) recent_runs
  where n <= 5
  group by job
)
select
  j.job,
  case
    when l.job is null then 'unknown'
    when l.status in ('waiting', 'running') and l.queued_at < now() - j.timeout then 'unknown'
    when l.status in ('waiting', 'running') then l.status
    when l.queued_at < now() - j.overdue then 'unknown'
    when l.status = 'failed' then 'failed'
    else 'idle'
  end as state,
  now() as observed_at,
  j.next_run_at,
  case when l.status = 'running' then l.started_at end as started_at,
  f.finished_at,
  case f.status when 'succeeded' then 'success' when 'failed' then 'failed' end as last_result,
  d.expected_seconds,
  l.release_tag,
  l.release_commit,
  l.installed_at,
  l.phase as progress_phase,
  l.events_attempted,
  l.events_total,
  l.events_solved,
  l.events_skipped
from jobs j
left join latest l using (job)
left join last_finished f using (job)
left join durations d using (job);

grant select on public.pipeline_status to anon, authenticated;

notify pgrst, 'reload schema';
commit;
