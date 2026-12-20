-- ADR-019: the extractor writes its own predicates. The registry, its packs
-- (including the GRC pack, which belongs to project-crucible) and the
-- candidate review queue go. Facts keep their predicate text.
DROP TABLE loom_predicate_candidates;
DROP TABLE loom_predicates;
DROP TABLE loom_predicate_packs;
ALTER TABLE loom_namespace_config DROP COLUMN predicate_packs;
