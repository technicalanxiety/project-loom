-- A summary's source_facts are now only the facts it cites (ADR-012
-- amendment 2026-12-20); cluster_facts records the whole cluster it was
-- synthesized from, so a partly-cited cluster still counts as covered.
ALTER TABLE loom_summaries
    ADD COLUMN cluster_facts UUID[] NOT NULL DEFAULT '{}';

-- Every summary before this change cited its whole cluster.
UPDATE loom_summaries SET cluster_facts = source_facts;
