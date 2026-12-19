# ADR-017: Passage retrieval over verbatim episodes

## Status

Accepted (December 2026).

## Context

Episodes are verbatim (ADR-005) and are the source of truth. Facts are
derived by a local LLM. Recall answers almost entirely from facts.

A hand-labelled sample of 100 facts from the `technical-anxiety`
namespace (December 2026) found 25% correct and useful, 27% true but
useless, and 48% wrong. Implied facts were 60% wrong. The errors are
systematic: a mention is read as a relation (photo credits become
`authored`), direction is swapped, and assistant turns in transcripts
get attributed as ownership.

Episode text barely reaches recall:

1. `profiles_for_class` runs `EpisodeRecall` only for `debug` and
   `compliance`. Writing, chat and architecture queries never search
   episodes.
2. Each episode has one embedding of its first 8,000 characters (ADR-011
   cap). 133 of 207 `technical-anxiety` episodes are longer than that,
   so the rest of their text can't be found by similarity search.
3. When an episode is selected, the whole episode goes into the package:
   up to 45,000 characters, of which only a few hundred are relevant.
4. The episode index is IVFFlat with 100 lists at the default of one
   probe. Below a few hundred rows the planner scans exactly. With
   thousands of rows it would search about 1% of the vectors.

## Decision

Retrieve verbatim **passages** of episodes on every query and put them
in the context package as the main evidence. Facts stay as structured
hints.

### Storage

`loom_episode_passages` is a derived, rebuildable table like
`loom_facts`:

| Column | Notes |
|---|---|
| `episode_id`, `namespace` | Namespace copied from the episode, for isolation (ADR-003) |
| `seq` | Order within the episode |
| `char_start`, `char_end` | Offsets into `loom_episodes.content` |
| `content` | The exact slice `content[char_start..char_end]` |
| `embedding vector(768)` | `nomic-embed-text`; HNSW index |
| `tsv tsvector` | Generated from `content`; GIN index |

A passage is an exact substring of the episode, not a paraphrase or
summary, so ADR-005 holds. Deleting or forgetting an episode deletes its
passages.

### Chunking

Split on paragraph boundaries (blank lines, which also separate
transcript turns), and pack paragraphs into passages of up to 1,600
characters. Neighbouring passages overlap by their shared boundary
paragraph when it is 400 characters or less. A paragraph longer than the
target is split into lines, a line into words, and a single word longer
than the target is cut at a character boundary. Offsets are character
offsets, matching Postgres `substr`.
Every passage is well under the 8,000-character embedding cap, so
nothing is truncated.

### Lifecycle

A scheduler task runs every minute and builds passages for live episodes
that have none, 20 episodes per batch until none are left. An embedding
error ends the pass; the episode is picked up again on the next tick.
Passage building happens outside episode processing:

- an episode is searchable before extraction finishes;
- an extraction failure doesn't hide its text from recall;
- passage failures don't count against ADR-007 retry attempts.

Rebuilding an episode's passages deletes and re-inserts them in one
transaction, so a re-run is safe.

### Retrieval

A `passage_search` profile replaces `EpisodeRecall`. Like summary lookup,
it runs on every query outside the three-profile cap, so classification
can't turn off the source text. It combines:

- the top passages by vector similarity to the query embedding, and
- the top passages by full-text match, which catches exact identifiers
  that embeddings blur (`PGID`, `GHSA-…`, file names). The query is
  `plainto_tsquery` with its terms joined by OR rather than AND, because
  a question's words rarely all appear in the passage that answers it,

30 from each arm, merged by reciprocal rank fusion (k = 60), keeping the
top 12. A candidate's relevance score is its cosine similarity to the
query, so a passage found only by full text scores low. The existing
four-dimension ranker then applies recency and provenance as it does to
other candidates.

With passages always on, `EpisodeRecall` leaves the class mappings:
`debug` is graph neighbourhood plus fact lookup, `compliance` and
`architecture` keep fact lookup (architecture adds graph neighbourhood),
and `writing` and `chat` are unchanged. The per-class memory weights
are unchanged too.
Adjacent passages from the same episode are kept as separate
candidates; neighbour expansion is out of scope.

### Compile

The six best-ranked passages (`PASSAGE_RESERVE`) are offered the
warm-tier budget before any other candidate; everything else, including
further passages, follows in score order. Class weights still rank
passages below facts for most classes, and without the reservation facts
derived from an episode took every slot ahead of its text. Six passages
cost at most about 1,200 tokens of the default 3,000-token budget. The
weights and the ranker are unchanged.

Passages render as
`<passage episode="…" seq="…" date="…" source="…" mode="…">…</passage>`,
with the verbatim text XML-escaped. Whole episodes no longer go into
packages.

### Measurement

A recall test, kept outside the repo because it holds namespace
content: questions about `technical-anxiety`, each with verbatim answer
phrases and the episode that holds them. `cli/recall-eval.py` asks each
question through `loom_think` and counts a hit when an answer phrase
appears in the package. Run it on the current engine for a baseline,
then after this change.

## Results

25 questions on `technical-anxiety`, run 18 December 2026 with
`cli/recall-eval.py`:

| | Baseline | Passages | + reserve | + reserve, 8,000 budget |
|---|---|---|---|---|
| Answer phrase in package | 8 / 25 | 16 / 25 | 21 / 25 | 22 / 25 |
| Answer episode cited | 18 / 25 | 20 / 25 | 23 / 25 | 24 / 25 |
| Average package (characters) | ~13.8K fact-only, ~120K with whole episodes | 17.4K | 18.7K | 29.4K |

Without the reservation, five misses (q01, q09, q14, q15, q22) had the
answer passage ranked first or second by passage search but no passages
in the package: architecture and chat give passages a weight of 0.5 and
0.4, and about 90 facts filled the budget first. The reservation brought
all five back.

The last column raises that namespace's `warm_tier_budget` from 3,000 to
8,000 in `loom_namespace_config`. That is runtime configuration, not part
of this change; Loom runs against local models, so a larger package costs
only context length. The three remaining misses rank outside the top 30
by vector similarity, so neither change reaches them.

## Consequences

### Positive

- Every query can reach the source text, including text past the
  8,000-character embedding cap.
- Answers come from verbatim text, not from the fact layer's inference.
  Fact quality matters less.
- Full-text search finds exact identifiers that vector similarity
  misses.
- Packages carry relevant excerpts, not whole transcripts.

### Negative

- 4,016 passages for the current corpus of 402 episodes, built in
  about two minutes on first start. The vectors take about 12 MB.
- Every `loom_think` runs two more queries (vector and full-text). Both
  are indexed.
- Passages are cut by paragraph packing, not by meaning, so an answer
  can be split across two passages.

### Neutral

- `loom_recall` is unchanged: it is still an entity-name fact lookup.
- `episode_recall` disappears as a profile name from audit rows and the
  dashboard. Older audit rows keep the old name.
- The single episode embedding stays. Passages don't replace it, and it
  can be removed later if nothing uses it.

## Amendment 2026-12-18: nomic-embed-text task prefixes

nomic-embed-text is trained with task prefixes, and Loom sent none. Every
embedding call now names a role (`EmbeddingRole` in `llm/embeddings.rs`):

| Role | Prefix | Used for |
|------|--------|----------|
| Query | `search_query: ` | the `loom_think` and benchmark query |
| Document | `search_document: ` | passages, facts, episodes, summaries |
| Symmetric | none | entities, procedures |

Entities and procedures stay unprefixed because their stored vectors are
also merge probes compared with each other against tuned thresholds
(entity resolution 0.92, health check 0.85, procedure dedup 0.88). The
document prefix raises every pairwise similarity: across the 701
procedures, pairs at or above 0.88 went from 0 to 244 and the median
from 0.52 to 0.64. Retuning those thresholds is a separate change.

Migration 030 clears fact and episode embeddings and truncates passages.
The embedding backfill (which now covers completed episodes) and the
passage job rebuild them. Entity and procedure vectors are kept.

**Evidence.** An offline bake-off scored the answer passage's rank in
the fused passage search for 57 questions across three namespaces
(technical-anxiety 25, project-loom 16, weaving-memory 16):

| Setup | Fused top 6 | Fused top 12 |
|-------|-------------|--------------|
| nomic, no prefixes (before) | 47 | 52 |
| nomic + prefixes | 49 | 53 |
| embeddinggemma + prompts, keyword at half weight | 51 | 54 |

The gains are small, and embeddinggemma's lead came from one namespace:
on the other two it tied nomic and ranked some answers far lower. The
prefixes cost only a re-embed, so they ship; the model stays. The
questions were written by Claude while reading the passages, so they
share wording with the answers and understate what queries written from
memory need. Keyword fusion keeps equal weight, which scored best with
nomic. Changing `EMBEDDING_MODEL` means revisiting the prefixes, since
they belong to this model.

