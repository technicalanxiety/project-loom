# ADR-015: Entity identity is the name within a namespace

## Status

Accepted. Amended 2026-12-20 (alias matching is case-insensitive),
2026-12-30 (reads check aliases) and 2027-01-01 (an alias on file wins).

## Context

Entities were unique on `(name, entity_type, namespace)`, and every
resolution pass (exact, alias, semantic) filtered by type. The extractor
does not type entities consistently: the same thing is a `service` in one
episode and a `technology` in the next. Each new type created a new
entity, so facts about one thing were split across several entities. On
2026-12-17, 116 names were split across 245 entities. "Claude" in
`technical-anxiety` alone was a `person` (25 facts), a `service` (18) and a
`technology` (9). The most common split was service vs technology (34
names).

The split hurt every downstream consumer. Recall and graph traversal saw
only one share of an entity's facts. Consolidation needs five facts on one
entity, so it summarized a fragment or nothing. The resolver's "prefer
fragmentation over collision" rule was doing harm here: these were not
ambiguous matches, they were exact names.

## Decision

An entity is identified by its name, case-insensitively, within a
namespace. `entity_type` is an attribute: the type the entity was created
with is kept, and later mentions typed differently resolve to it.

- **Schema** (migration 028): `UNIQUE(name, entity_type, namespace)` is
  replaced by a unique index on `(namespace, lower(name))` among live
  entities. The old constraint also counted soft-deleted rows, so a
  forgotten entity could never be re-created under its own name.
- **Resolution:** pass 1 (exact) and pass 2 (alias) match on name and
  namespace, case-insensitively, whatever the type. Pass 3 (semantic) still compares within one
  type. Names that are only similar are where type tells things apart
  ("Claude Desktop" the service vs "Claude Desktop template" the document),
  and there the resolver still prefers fragmentation.
- **Insert:** `insert_entity` returns the live entity with the name if one
  exists. Its `ON CONFLICT DO NOTHING` on the new index covers a concurrent
  insert of the same name.
- **Merging:** the SQL function `loom_merge_entities(source, target)` is the
  only implementation of an entity merge. Migration 028 used it to merge
  every existing same-name group into the member with the most current facts
  (oldest on a tie). The dashboard's conflict Merge calls it as well.

## Consequences

### Positive

- A name resolves to one entity, so its facts, recall and consolidation
  cluster are whole.
- Merge behaviour exists in one place, used by both the migration and the
  dashboard.
- Forgotten entities can be re-learned under their own name.

### Negative

- True homonyms within a namespace (two different things with one name)
  now collide into one entity. None were found in the data merged by
  migration 028. If one appears, the fix is a more specific name, not a
  type.
- The surviving entity keeps its first type, which may be the less apt
  one. Type is no longer part of identity, so a wrong type only affects
  display and type-scoped semantic matching.
- Migration 028's merge is not reversible by migration. Merged entities are
  soft-deleted with `properties.merged_into`, and folded facts are
  soft-deleted, so the data remains in the database.

### Neutral

- `loom_resolution_conflicts` still records `entity_type`; conflict merge
  finds the separately created entity by name alone.

## Amendment 2026-12-20: alias matching ignores case

Pass 2 looked aliases up with JSON containment (`aliases @> ["Loom"]`),
which is case-sensitive. `Project Loom` carried the alias `loom`, so an
extracted `Loom` missed it and became a second entity; `project-loom`
did the same. The `project-loom` namespace ended up with `Loom`,
`Project Loom` and `project-loom` as separate nodes, splitting the
project's facts three ways.

`query_entities_by_alias` now compares `lower(alias)` to the lowered name,
as entity names already are compared. The GIN index on
`properties->'aliases'` no longer serves this query; at this scale a scan of
one namespace's entities is cheap. Duplicates created before the fix are
merged with `loom_merge_entities`; they are not merged automatically.

## Amendment 2026-12-30: reads check aliases

Only extraction looked at aliases. Merging `Super Loom` into `Project
Crucible` therefore made `loom_recall` return nothing for `Super Loom`,
although the alias was stored, and `loom_think` no longer reached the entity
through the graph when a question used the old name.

- `loom_recall` tries the entity's name, then aliases. A live entity's own name
  wins, as in resolution. If several entities share the alias, all are returned.
- The graph lookup in `loom_think` also starts from entities with an alias that
  appears whole in the question, ignoring case and punctuation. Matching each
  word of the question instead would miss short aliases (`CE`) and ones of
  several words. Name matching is unchanged.

## Amendment 2027-01-01: an alias on file wins

Pass 2 pooled two kinds of match: the extracted name on file as an entity's
alias, and the extractor's own aliases matching an entity's name. More than one
candidate meant ambiguous, so a new entity was created. An extracted `Loom` with
the alias `loom-engine` therefore matched both `Project Loom`, where `Loom` was
on file, and `loom-engine`, and became a third entity. From then on pass 1
matched it exactly. The full re-extract of 2026-12-30 created 19 entities whose
name was already on file as an alias, holding about 400 facts.

- An alias on file is checked first, and the extractor's aliases are used only
  when no entity has the name on file. Those aliases are guesses from one
  episode; the ones on file include the user's.
- A new entity does not store an alias that is already another live entity's
  name or alias. Otherwise the alias is on two entities and its next mention is
  ambiguous, which is how `Super Loom` split.
- An alias on file for several entities is still ambiguous and still creates a
  new entity.

A wrong alias on file now always wins, where the extractor's aliases could
sometimes block it. Of those 19, one was a wrong alias on file. The fix for that
is to correct the alias.
