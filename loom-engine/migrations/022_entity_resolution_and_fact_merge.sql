-- 022: entity embeddings by name and type; one current fact per triple.
--
-- Entity embeddings were "{name}: {whole episode}", so entities from one
-- episode embedded as near-duplicates (Caddy vs React: 0.98) and pass-3
-- resolution merged distinct things. The pipeline now embeds "{name} ({type})"
-- and fills in any entity with a NULL embedding before resolving, so clearing
-- the old vectors re-embeds every entity on its namespace's next episode.
UPDATE loom_entity_state SET embedding = NULL WHERE embedding IS NOT NULL;

-- Facts were unique per (triple, source_episodes), so each episode restating
-- a fact created another current row. Merge each group of current duplicates
-- into its oldest row, then make the triple itself unique among current facts.
CREATE TEMP TABLE fact_merge ON COMMIT DROP AS
SELECT id AS dup_id, keeper_id
FROM (
  SELECT id,
         first_value(id) OVER w AS keeper_id,
         row_number() OVER w AS rn
  FROM loom_facts
  WHERE deleted_at IS NULL AND valid_until IS NULL
  WINDOW w AS (
    PARTITION BY namespace, subject_id, predicate, object_id
    ORDER BY created_at NULLS LAST, id
  )
) ranked
WHERE rn > 1;

UPDATE loom_facts k
SET source_episodes = ARRAY(
      SELECT DISTINCT ep
      FROM loom_facts g, unnest(g.source_episodes) ep
      WHERE g.id = k.id
         OR g.id IN (SELECT dup_id FROM fact_merge WHERE keeper_id = k.id)
    ),
    evidence_strength = CASE
      WHEN EXISTS (
        SELECT 1 FROM loom_facts g
        WHERE g.id IN (SELECT dup_id FROM fact_merge WHERE keeper_id = k.id)
          AND g.evidence_strength = 'explicit'
      ) THEN 'explicit'
      ELSE k.evidence_strength
    END
WHERE k.id IN (SELECT keeper_id FROM fact_merge);

-- Point anything that referenced a duplicate at the kept row.
UPDATE loom_summaries s
SET source_facts = ARRAY(
      SELECT DISTINCT COALESCE(m.keeper_id, f)
      FROM unnest(s.source_facts) f
      LEFT JOIN fact_merge m ON m.dup_id = f
    )
WHERE s.source_facts && ARRAY(SELECT dup_id FROM fact_merge);

UPDATE loom_facts f
SET superseded_by = m.keeper_id
FROM fact_merge m
WHERE f.superseded_by = m.dup_id;

UPDATE loom_facts
SET deleted_at = now()
WHERE id IN (SELECT dup_id FROM fact_merge);

DROP INDEX IF EXISTS idx_facts_episode_triple_provenance;

CREATE UNIQUE INDEX idx_facts_current_triple
  ON loom_facts (namespace, subject_id, predicate, object_id)
  WHERE deleted_at IS NULL AND valid_until IS NULL;
