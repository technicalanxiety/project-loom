-- ADR-023: what a thing in this namespace is and who created it, in the
-- user's words. The fact check reads approved rows; drafts have no effect.
CREATE TABLE loom_definitions (
  id           UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  namespace    TEXT NOT NULL,
  name         TEXT NOT NULL CHECK (btrim(name) <> ''),
  entity_type  TEXT NOT NULL CHECK (entity_type IN (
    'person', 'organization', 'project', 'service', 'technology',
    'pattern', 'environment', 'document', 'metric', 'decision'
  )),
  definition   TEXT NOT NULL CHECK (btrim(definition) <> ''),
  -- Who created it; NULL if unknown or not applicable.
  origin       TEXT CHECK (btrim(origin) <> ''),
  aliases      TEXT[] NOT NULL DEFAULT '{}',
  -- Where the definition was taken from.
  source       TEXT,
  status       TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft', 'approved')),
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE UNIQUE INDEX idx_definitions_namespace_name
  ON loom_definitions (namespace, lower(name));
