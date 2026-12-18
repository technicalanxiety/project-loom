-- 030: re-embed query-facing vectors with nomic-embed-text task prefixes.
--
-- Queries are now embedded as "search_query: ..." and passages, facts,
-- episodes and summaries as "search_document: ...". Vectors stored without
-- the prefix would be compared against prefixed queries, so clear them: the
-- embedding backfill (startup, then every 15 minutes) refills facts and
-- episodes, and the one-minute passage job rebuilds passages. Entities and
-- procedures stay unprefixed (their vectors are merge probes with tuned
-- thresholds) and keep their embeddings. Summaries are left alone: there
-- were none when this was written, and new ones get the document prefix.
UPDATE loom_fact_state SET embedding = NULL WHERE embedding IS NOT NULL;
UPDATE loom_episodes SET embedding = NULL WHERE embedding IS NOT NULL;
TRUNCATE loom_episode_passages;
