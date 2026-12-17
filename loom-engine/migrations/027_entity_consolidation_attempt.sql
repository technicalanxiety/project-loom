-- 027_entity_consolidation_attempt.sql
-- When consolidation last tried to synthesize a summary for this entity,
-- whatever the outcome. Cluster selection orders by it (NULLS FIRST), so an
-- entity that keeps failing synthesis moves behind the rest of the queue
-- instead of taking one of the 20 per-run slots every night.
ALTER TABLE loom_entities
  ADD COLUMN IF NOT EXISTS consolidation_attempted_at TIMESTAMPTZ;
