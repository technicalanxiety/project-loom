-- 025_backfill_namespace_config.sql
-- Every namespace with episodes gets a loom_namespace_config row.
--
-- The scheduled jobs (consolidation, tier management) and the dashboard's
-- namespace list iterate this table, but nothing created rows for new
-- namespaces, so on hosts that never configured one by hand those jobs
-- silently did nothing. insert_episode now creates the row on first use;
-- this backfills namespaces that already exist. All columns take the
-- table's declared defaults.
INSERT INTO loom_namespace_config (namespace)
SELECT DISTINCT namespace FROM loom_episodes
ON CONFLICT (namespace) DO NOTHING;
