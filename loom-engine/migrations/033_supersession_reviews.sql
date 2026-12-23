-- ADR-021: the user's decisions on supersessions.
--
-- `restored` overrules the judge: the old fact is current again, and the same
-- new fact may not retire it. `kept` confirms the judge.
--
-- Rows point at facts instead of copying their text. A re-extract replaces
-- the fact rows but keeps the old ones soft-deleted, and entity merges
-- repoint soft-deleted facts too, so a decision is matched by triple.
CREATE TABLE loom_supersession_reviews (
  old_fact_id  UUID NOT NULL REFERENCES loom_facts(id),
  new_fact_id  UUID NOT NULL REFERENCES loom_facts(id),
  decision     TEXT NOT NULL CHECK (decision IN ('kept', 'restored')),
  decided_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  PRIMARY KEY (old_fact_id, new_fact_id)
);

-- Latest decision on this pair of facts, or on an earlier pair with the same
-- two triples; NULL if the user has not decided.
CREATE FUNCTION loom_supersession_decision(p_old UUID, p_new UUID)
RETURNS TEXT LANGUAGE sql STABLE AS $$
  SELECT r.decision
  FROM loom_supersession_reviews r
  JOIN loom_facts ro ON ro.id = r.old_fact_id
  JOIN loom_facts rn ON rn.id = r.new_fact_id
  JOIN loom_facts o ON o.id = p_old
  JOIN loom_facts n ON n.id = p_new
  WHERE (ro.namespace, ro.subject_id, ro.predicate, ro.object_id)
      = (o.namespace, o.subject_id, o.predicate, o.object_id)
    AND (rn.namespace, rn.subject_id, rn.predicate, rn.object_id)
      = (n.namespace, n.subject_id, n.predicate, n.object_id)
  ORDER BY r.decided_at DESC
  LIMIT 1
$$;
