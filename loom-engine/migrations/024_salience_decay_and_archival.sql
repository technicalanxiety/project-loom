-- 024_salience_decay_and_archival.sql
-- Memory lifecycle (ADR-013): salience decay, warm-tier archival.

-- Facts gain a third tier. 'archived' facts are kept (and still reachable
-- by naming one of their entities) but are left out of similarity retrieval.
ALTER TABLE loom_fact_state DROP CONSTRAINT IF EXISTS loom_fact_state_tier_check;
ALTER TABLE loom_fact_state
  ADD CONSTRAINT loom_fact_state_tier_check CHECK (tier IN ('hot', 'warm', 'archived'));

-- When salience was last brought up to date (by decay or by a selection).
-- Decay is applied for the time elapsed since this stamp, so a missed or
-- repeated scheduler run neither skips nor doubles a day's decay.
ALTER TABLE loom_entity_state ADD COLUMN IF NOT EXISTS salience_decayed_at TIMESTAMPTZ;
ALTER TABLE loom_fact_state   ADD COLUMN IF NOT EXISTS salience_decayed_at TIMESTAMPTZ;

ALTER TABLE loom_namespace_config
  ADD COLUMN IF NOT EXISTS salience_daily_decay FLOAT DEFAULT 0.95
    CHECK (salience_daily_decay > 0 AND salience_daily_decay <= 1),
  ADD COLUMN IF NOT EXISTS archival_ttl_days INT DEFAULT 90
    CHECK (archival_ttl_days > 0);
