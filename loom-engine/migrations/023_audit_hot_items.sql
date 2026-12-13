-- 023_audit_hot_items.sql
-- Record which hot-tier items each compiled package carried.
-- selected_items only lists warm-tier candidates (with score breakdowns), so
-- the audit trace could not say which hot items a query surfaced, and
-- forgetting could not find those queries to clear their query_text.
-- Shape: [{"id": uuid, "memory_type": text}]. NULL on rows written before
-- this migration.

ALTER TABLE loom_audit_log ADD COLUMN hot_items JSONB;
