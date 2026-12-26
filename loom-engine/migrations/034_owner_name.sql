-- ADR-022: who writes the "Human:" and "User:" lines in this namespace's
-- chats. NULL means unknown, and extraction prompts say nothing about it.
ALTER TABLE loom_namespace_config
  ADD COLUMN owner_name TEXT CHECK (btrim(owner_name) <> '');
