-- 021_predicate_cardinality.sql
-- Predicate cardinality, repair of wrongly superseded facts, and removal of
-- dead procedure decay columns.

-- Supersession ("a newer fact with the same subject and predicate retires the
-- old one") is only correct for predicates that hold one value at a time.
-- Default is many-valued: a missed supersession is recoverable later, a wrong
-- one hides a fact that was still true. Custom predicates the extractor
-- invents are not in this table at all and are treated as many-valued.
ALTER TABLE loom_predicates
  ADD COLUMN single_valued BOOLEAN NOT NULL DEFAULT false;

UPDATE loom_predicates
SET single_valued = true
WHERE predicate IN (
  -- core
  'replaced_by',              -- a thing is replaced by one successor
  'owned_by',                 -- one accountable owner
  -- grc
  'scoped_as',                -- one scope classification at a time
  'superseded_in_context_by'  -- one successor in a regulatory context
);

-- Repair: before this migration every predicate was treated as single-valued.
-- Restore any fact that was retired by a fact with the same subject and a
-- predicate that is not single-valued. The only code path that sets
-- 'superseded' is extraction, which always inserts 'extracted', so that is
-- the status to restore. Tier is left as-is; tier management re-promotes.
-- Summaries invalidated by the wrong supersession stay invalidated; the next
-- consolidation run re-synthesizes them.
UPDATE loom_facts AS old
SET valid_until = NULL,
    superseded_by = NULL,
    evidence_status = 'extracted'
FROM loom_facts AS new
WHERE old.superseded_by = new.id
  AND old.evidence_status = 'superseded'
  AND old.deleted_at IS NULL
  AND new.subject_id = old.subject_id
  AND new.predicate = old.predicate
  AND NOT EXISTS (
    SELECT 1 FROM loom_predicates p
    WHERE p.predicate = old.predicate
      AND p.single_valued
  );

-- last_matched_at was never written and decay_eligible_at was never read.
-- Procedure staleness is measured from last_observed, which reinforcement
-- updates.
ALTER TABLE loom_procedures
  DROP COLUMN IF EXISTS last_matched_at,
  DROP COLUMN IF EXISTS decay_eligible_at;
