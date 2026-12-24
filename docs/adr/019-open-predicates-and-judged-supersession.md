# ADR-019: Open predicates and LLM-judged supersession

## Status

Accepted (2026-12-20). Supersedes the predicate registry (migrations 003,
004, 012, 013, 021) and the "Supersession" section of ADR-012. The user can
overrule the judge since ADR-021. Amended 2026-12-24: the object must be
needed (see the end).

## Context

Fact extraction has always been steered by a predicate registry: a `core`
pack of 29 predicates and a 24-predicate `grc` pack, injected into the
fact prompt per namespace (`loom_namespace_config.predicate_packs`), with
extractor-invented predicates tracked as candidates for an operator to map
or promote. Supersession keys on it: a new fact retires an old one only
when both share a subject and a predicate flagged `single_valued`.

On 2026-12-20 the live database (2,326 current facts, six namespaces)
showed what that bought:

- **The registry flattens facts.** `uses` (711), `is_part_of` (383) and
  `contains` (280) are 59% of all current facts. "Qwen3.8 is on trial as
  the extraction model, replacing gemma4" is stored as `Project Loom uses
  Qwen3.8`: true, but the part worth remembering is gone. The prompt asks
  for "the most specific canonical predicate", and the most specific one
  available is usually generic.
- **Supersession has never fired.** Zero facts have ever been superseded.
  Only four predicates are single-valued (`owned_by`, `replaced_by`,
  `scoped_as`, `superseded_in_context_by`), they appear on 17 facts, and
  none of those ever conflicted. Meanwhile `Project Loom uses gemma4` and
  `Project Loom uses Qwen3.8` are both current. Archival (ADR-013) has not
  helped either: it needs 90 days of disuse, and nothing is that old yet.
  Stale facts are the problem active forgetting exists to solve, and for
  facts nothing is solving it.
- **The candidate workflow is unused.** 140 candidates, none mapped or
  promoted.
- **The GRC pack does not belong here.** It is for project-crucible's
  audit domain, not personal memory. No namespace ever enabled it, but its
  rows, the pack machinery and the dashboard pages for it ship with Loom.
- **Little reads the predicate value.** Retrieval and package compilation
  pass it through. Graph traversal follows edges whatever their label.
  The consumers are supersession (above), the extraction prompt, the
  benchmark's predicate recall, and the dashboard.

ADR-018 (Proposed) already moves recall onto passages, so the fact's main
remaining jobs are the entity graph, consolidation summaries, `loom_recall`
and, if it worked, telling Loom when something stopped being true.

## Decision

### 1. The extractor writes its own predicate

The fact prompt no longer carries a registry. It asks for a short
snake_case verb phrase that says what the text says, as specifically as
the text says it (`extracts_facts_with`, not `uses`). The `custom` key
leaves the prompt and the JSON Schema together, so the schema still covers
every key the example shows, in order (ADR-011).

The `predicate` column, the current-triple unique index and every reader
stay as they are. A fact is still a triple; only the vocabulary opens.

Existing facts are not rewritten. A namespace gets open predicates on its
old episodes when the operator re-extracts it
(`POST /dashboard/api/namespaces/{ns}/reextract`).

### 2. The registry goes

Migration 032 drops `loom_predicate_candidates`, `loom_predicates`,
`loom_predicate_packs` and `loom_namespace_config.predicate_packs`. The
dashboard's Predicates and pack pages and their endpoints go with them.
The GRC pack, if project-crucible wants it, lives in project-crucible.

### 3. Supersession is judged, not keyed

After an episode's facts are inserted, one schema-constrained LLM call
decides which existing facts the new ones make no longer true.

- **Candidates.** Current facts in the namespace (not deleted, not
  superseded) that share an entity, as subject or object, with any new
  fact, excluding the new batch itself. Each fact is dated by when it was
  *asserted*: the latest `occurred_at` of its source episodes, falling back
  to `valid_from`. Fact `valid_from` is insert time, so it cannot tell an
  old conversation imported late from a new one. A candidate asserted after
  the newest new fact is left out, and a pair whose old fact was asserted
  after its new fact is dropped, so a late import cannot retire newer
  knowledge. Facts sharing a subject come first, then the most recently
  asserted; at most 80 go in the prompt. With no candidates, there is no
  call.
- **Call.** New facts are labelled `N1`…`Nn` and candidates `E1`…`Em`,
  each with its assertion date, as consolidation labels facts (ADR-012).
  The prompt is `prompts/supersession.txt`; the Runtime page shows the call
  as the `supersede` stage (ADR-010). The
  model returns `{"superseded": [{"old": "E3", "new": "N1"}]}`. It runs on
  `EXTRACTION_MODEL` with `Thinking::Off` (temperature 0.1, 4,096-token
  cap), like synthesis.
- **Bias.** The prompt is told that a wrong supersession hides a fact that
  is still true and a missed one costs little: supersede only when the new
  fact replaces, changes or ends what the old one states. Two things a
  subject uses, contains or works with at once are not a conflict.
- **Effect.** Unchanged from ADR-012: the old fact's `valid_until`
  becomes the new fact's `valid_from`, `superseded_by` points at it, its
  status becomes `superseded`, and summaries citing it are invalidated.
  Labels the model invents, or pairs outside the label ranges, are dropped
  with a warning.
- **Failure.** A failed call is logged at warn level and the episode
  completes. Failing the episode would re-run its whole extraction under
  ADR-007 backoff to retry one cheap judgment, and a missed supersession is
  the safe error.
- **Order.** The worker claims pending episodes by `occurred_at` (ADR-007
  amendment), so a namespace re-extract or a late vendor import replays
  history in the order it happened. A retried episode still runs late, and
  with the worker's 4 concurrent slots,
  episodes close together in time can still finish out of order; facts
  from those episodes don't see each other until written.
- **Retries.** Re-entry stays idempotent (CLAUDE.md, ADR-007): facts
  superseded on an earlier attempt are no longer candidates, and new facts
  that came back non-current are not sent as new facts.

### 4. Benchmark precision drops predicate recall

`details.retrieval_precision` was the mean of entity recall and exact
predicate recall against the seed's expected facts. Open predicates make
exact predicate matching meaningless, so it becomes entity recall alone.
Runs before and after this change are not comparable on that column; the
headline `precision` column (answer mentions) is unaffected.

## Consequences

### Positive

- Facts keep what the text said; the predicate carries meaning instead of
  a category.
- Supersession can fire on any relationship, which makes "Loom uses
  gemma4" go stale when "Loom extracts facts with Qwen3.8" arrives.
- Four tables, a column, two dashboard pages, the candidate tracking code
  and the GRC seed data are gone.

### Negative

- One more LLM call per episode that has candidates. It is small next to
  extraction (facts only, no episode text, no thinking), but on Qwen3.8 it
  can make Ollama swap models just as synthesis can.
- The predicate vocabulary is no longer controlled. Near-synonyms
  (`extracts_with`, `uses_for_extraction`) will coexist. Exact-triple
  dedup catches fewer duplicates, and supersession must recognise a
  replacement across different wording.
- The judge sees facts, not the episode. When the facts alone cannot show
  that one replaced another, it should (and is told to) leave both.
- Benchmark `retrieval_precision` history breaks at this change.

### Neutral

- Old facts keep their registry predicates until re-extracted.
- `cli/extraction-bakeoff.py` builds the same prompt as the engine and
  drops its predicate block too.
- Entity duplicates within a namespace (`Loom`, `Project Loom`) are not a
  predicate problem; they are merged with `loom_merge_entities` under
  ADR-015.

## Amendment 2026-12-24: no filler objects

With open predicates, a statement about one entity could be written whole
into the predicate, and the required object filled with whatever was near:
`Qwen3.8 | cannot_finish_within_300s_timeout_on_hard_episodes | gemma4`.
True up to the last word, and in the graph an edge between two things the
text never related. That fact retired a correct one before the user
restored it.

An optional object was considered and rejected. A statement without a clear
object has no relationship to record; its text stays searchable as a passage
(ADR-017). The fact prompt now says:

- **Object.** The specific, named thing the predicate acts on. The fact must
  need it to say what the text says. A statement about the subject alone, or
  about a vague group ("hard episodes"), is skipped.
- **Conditions.** A limit in the text stays in the predicate; if it does not
  fit, the fact is skipped rather than stated as always true:
  `Qwen3.8 | times_out_on_hard_episodes_under | 300 s timeout`.

Three episodes that had padded heavily, three runs per prompt, entity names
shuffled as the engine's `HashMap` does, labelled blind by one judge
(Claude):

| Facts | Old prompt | New prompt |
|---|---|---|
| Good | 78 | 68 |
| Padded | 20 | 1 |
| Wrong otherwise | 10 | 2 |
| Arguable | 16 | 4 |

Padding comes in bursts: all 20 came from 3 of the 9 old-prompt runs, so a
single run per prompt cannot measure it. The condition rule is less proven:
facts missing their condition went from 11 to 5 over six episodes run once,
mostly in one episode. ADR-020 has the matching fact-check rules.

Not addressed: facts credited to the wrong person because a transcript only
says "Human". Existing padded facts stay until their episode is
re-extracted.
