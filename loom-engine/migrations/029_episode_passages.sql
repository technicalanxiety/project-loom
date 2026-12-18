-- ADR-017: verbatim passages of episodes, searched on every loom_think.
--
-- Derived and rebuildable. Each row is an exact substring of its episode's
-- content: content = substr(episode.content, char_start + 1, char_end - char_start).
-- Offsets count characters, not bytes, so they line up with Postgres substr.

CREATE TABLE loom_episode_passages (
  id          UUID PRIMARY KEY DEFAULT gen_random_uuid(),
  episode_id  UUID NOT NULL REFERENCES loom_episodes(id) ON DELETE CASCADE,
  namespace   TEXT NOT NULL,
  seq         INT NOT NULL,
  char_start  INT NOT NULL,
  char_end    INT NOT NULL,
  content     TEXT NOT NULL,
  embedding   vector(768) NOT NULL,
  tsv         tsvector GENERATED ALWAYS AS (to_tsvector('english', content)) STORED,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (episode_id, seq),
  CHECK (char_end > char_start)
);

-- HNSW, not IVFFlat: IVFFlat at the default single probe searches about 1%
-- of the lists once the table outgrows a sequential scan.
CREATE INDEX idx_passages_embedding ON loom_episode_passages
  USING hnsw (embedding vector_cosine_ops);
CREATE INDEX idx_passages_tsv ON loom_episode_passages USING gin (tsv);
CREATE INDEX idx_passages_namespace ON loom_episode_passages (namespace);
