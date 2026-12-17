-- 028_entity_identity_by_name.sql
-- An entity is identified by its name within a namespace; entity_type is an
-- attribute. Identity used to include the type, so every time extraction
-- typed the same thing differently ("Claude" as person, service and
-- technology) it became a separate entity, each holding a share of the facts.
--
-- 1. loom_merge_entities(): the one implementation of merging an entity into
--    another, used below and by the dashboard's conflict Merge.
-- 2. Merge every group of live entities that share a lowercased name in a
--    namespace into the one with the most current facts (oldest on a tie).
-- 3. Replace UNIQUE(name, entity_type, namespace) with uniqueness of
--    (namespace, lower(name)) among live entities. The old constraint also
--    counted soft-deleted rows, so a forgotten entity could never be
--    re-created under its own name and type.

-- Merge p_source into p_target (same namespace) and soft-delete p_source:
-- - current facts are repointed; one that would duplicate a target fact is
--   folded into it (sources unioned), and one between the two entities
--   (which would become a self-loop) is deleted;
-- - historical and deleted facts are repointed so history stays attached;
-- - summaries citing removed facts, or about p_source, are invalidated;
-- - the target gains p_source's source episodes, and its name and aliases
--   as aliases, so later mentions resolve to the target by alias.
-- The caller provides the transaction.
CREATE FUNCTION loom_merge_entities(
  p_source UUID,
  p_target UUID,
  OUT facts_repointed BIGINT,
  OUT facts_folded BIGINT,
  OUT facts_deleted BIGINT,
  OUT summaries_invalidated BIGINT
) LANGUAGE plpgsql AS $$
DECLARE
  ns TEXT;
  removed UUID[];
  f RECORD;
  subj UUID;
  obj UUID;
  existing UUID;
BEGIN
  facts_repointed := 0;
  facts_folded := 0;

  SELECT namespace INTO STRICT ns FROM loom_entities WHERE id = p_source;

  WITH deleted AS (
    UPDATE loom_facts SET deleted_at = now()
    WHERE namespace = ns AND deleted_at IS NULL AND valid_until IS NULL
      AND ((subject_id = p_source AND object_id = p_target)
        OR (subject_id = p_target AND object_id = p_source))
    RETURNING id
  )
  SELECT COALESCE(array_agg(id), '{}') INTO removed FROM deleted;
  facts_deleted := cardinality(removed);

  -- One current row per triple (idx_facts_current_triple), so a fact that
  -- would duplicate a target fact is folded instead of repointed.
  FOR f IN
    SELECT id, subject_id, predicate, object_id, source_episodes
    FROM loom_facts
    WHERE namespace = ns AND deleted_at IS NULL AND valid_until IS NULL
      AND (subject_id = p_source OR object_id = p_source)
  LOOP
    subj := CASE WHEN f.subject_id = p_source THEN p_target ELSE f.subject_id END;
    obj := CASE WHEN f.object_id = p_source THEN p_target ELSE f.object_id END;

    SELECT id INTO existing FROM loom_facts
    WHERE namespace = ns AND subject_id = subj AND predicate = f.predicate
      AND object_id = obj AND deleted_at IS NULL AND valid_until IS NULL;

    IF FOUND THEN
      UPDATE loom_facts
      SET source_episodes = source_episodes || ARRAY(
            SELECT ep FROM unnest(f.source_episodes) ep WHERE ep <> ALL(source_episodes))
      WHERE id = existing;
      UPDATE loom_facts SET deleted_at = now() WHERE id = f.id;
      removed := removed || f.id;
      facts_folded := facts_folded + 1;
    ELSE
      UPDATE loom_facts SET subject_id = subj, object_id = obj WHERE id = f.id;
      facts_repointed := facts_repointed + 1;
    END IF;
  END LOOP;

  UPDATE loom_facts SET subject_id = p_target WHERE namespace = ns AND subject_id = p_source;
  UPDATE loom_facts SET object_id = p_target WHERE namespace = ns AND object_id = p_source;

  UPDATE loom_summaries SET invalidated_at = now()
  WHERE namespace = ns AND invalidated_at IS NULL AND deleted_at IS NULL
    AND (source_facts && removed OR subject_entity_id = p_source);
  GET DIAGNOSTICS summaries_invalidated = ROW_COUNT;

  UPDATE loom_entities t
  SET source_episodes = COALESCE(t.source_episodes, '{}') || ARRAY(
        SELECT ep FROM unnest(COALESCE(s.source_episodes, '{}')) ep
        WHERE ep <> ALL(COALESCE(t.source_episodes, '{}'))),
      properties = jsonb_set(
        COALESCE(t.properties, '{}'), '{aliases}',
        COALESCE((
          SELECT jsonb_agg(DISTINCT a)
          FROM (
            SELECT jsonb_array_elements_text(
                     COALESCE(t.properties->'aliases', '[]'::jsonb)) AS a
            UNION SELECT s.name
            UNION SELECT jsonb_array_elements_text(
                     COALESCE(s.properties->'aliases', '[]'::jsonb))
          ) names
          WHERE lower(a) <> lower(t.name)
        ), '[]'::jsonb))
  FROM loom_entities s
  WHERE t.id = p_target AND s.id = p_source;

  UPDATE loom_entities
  SET deleted_at = now(),
      properties = jsonb_set(COALESCE(properties, '{}'), '{merged_into}', to_jsonb(p_target::text))
  WHERE id = p_source;
END;
$$;

DO $$
DECLARE
  dup RECORD;
BEGIN
  FOR dup IN
    WITH live AS (
      SELECT e.id, e.namespace, lower(e.name) AS key, e.created_at,
             (SELECT count(*) FROM loom_facts f
              WHERE (f.subject_id = e.id OR f.object_id = e.id)
                AND f.deleted_at IS NULL AND f.valid_until IS NULL) AS facts
      FROM loom_entities e
      WHERE e.deleted_at IS NULL
    ),
    ranked AS (
      SELECT id, first_value(id) OVER w AS target, row_number() OVER w AS rn
      FROM live
      WINDOW w AS (PARTITION BY namespace, key ORDER BY facts DESC, created_at, id)
    )
    SELECT id, target FROM ranked WHERE rn > 1
  LOOP
    PERFORM loom_merge_entities(dup.id, dup.target);
  END LOOP;
END;
$$;

ALTER TABLE loom_entities DROP CONSTRAINT loom_entities_name_entity_type_namespace_key;

CREATE UNIQUE INDEX idx_entities_namespace_name
  ON loom_entities (namespace, lower(name))
  WHERE deleted_at IS NULL;
