-- 026_scheduler_runs.sql
-- Last run of each scheduled job, so jobs run at clock times and catch up
-- once after downtime instead of firing 24 h after every engine restart.
--
-- `task` is the job name, or `consolidation:<namespace>` for per-namespace
-- consolidation. `last_started_at` is written before the job runs: a job
-- that fails or is interrupted waits for its next slot rather than retrying
-- on every scheduler tick.
CREATE TABLE loom_scheduler_runs (
  task              TEXT PRIMARY KEY,
  last_started_at   TIMESTAMPTZ NOT NULL,
  last_finished_at  TIMESTAMPTZ,
  last_error        TEXT
);
