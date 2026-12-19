# ADR-018: Passages, not facts, are the recall evidence

## Status

Proposed (2026-12-19). Accept or reject after the Qwen3.8 extraction
trial (ADR-009 amendment, 2026-12-19) re-runs the recall comparison
below on Qwen-extracted facts.

## Context

ADR-017 made verbatim passages the main evidence in a context package
and kept facts as "structured hints". Facts still compete with passages
for the warm-tier budget: for most task classes, `loom_think` runs fact
lookup and graph traversal alongside passage search, and the ranker
mixes all three.

Facts are expensive. Extraction is the slowest stage of the pipeline
(2–3.5 minutes per episode with thinking on), it needs a 26B-class model
resident, and it is where nearly all of the project's quality work has
gone: prompt tightening, thinking mode, two model bake-offs. After all
of that, the labelled technical-anxiety sample is 63% correct, 22% true
but useless, and 15% wrong.

On 2026-12-19 we measured what facts add to recall. An evaluation-only
switch made `loom_think` keep only passage candidates (and drop
hot-tier items); everything else was unchanged. Each question was run
both ways. The package was checked for the answer, and a reader
(`gemma4-26b-24k`, temperature 0.1, thinking off) answered from the
package alone, told to say "not in context" when it couldn't.

**57 questions with answer patterns** (`cli/recall-eval.py` sets):

| | With facts | Passages only |
|---|---|---|
| Answer text in package | 49 | 52 |
| Reader correct | 47 | 49 |
| Average package size | ~21K chars | ~19K chars |

On three questions (Docker cache cleanup, migration naming rules, the
btop-style view) facts filled the budget and pushed out the passage
that held the answer. No package held the answer with facts and lost it
without them. The reader did better with facts on 2 questions and
without them on 4, so facts sometimes help the reader frame an answer
whose text is in both packages.

**18 blind questions** written by the namespace owner (nine, asked in
both `technical-anxiety` and `technical-anxiety-blog`), answers graded
with the condition hidden: a tie, 13 correct, 2 partial and 3 not in
context each, with the same misses. One miss was correct abstention
(the answer is in no episode); one was a passage-ranking miss that
facts did not make up for.

Limits of the evidence: a single local reader, about 75 questions, two
namespaces, and facts from gemma4 rather than the more precise Qwen3.8.

## Decision

Proposed:

1. **`loom_think` stops putting facts in the warm tier by default.**
   Passage search fills the warm-tier budget. Fact lookup and graph
   traversal no longer run in `loom_think` unless the namespace opts in.
2. **Per-namespace opt-in.** A `recall_facts BOOLEAN NOT NULL DEFAULT
   false` column on `loom_namespace_config` restores today's behaviour
   for a namespace where facts prove useful.
3. **Hot-tier items stay.** They are operator-pinned, not inferred, and
   the experiment's removal of them was a simplification, not a finding.
4. **Extraction keeps running.** Entities and facts still feed the
   dashboard's entity graph, fact supersession, consolidation summaries
   and `loom_recall` (an explicit entity-name fact lookup). Whether to
   make extraction itself optional per namespace is left to a later ADR,
   once we know whether anything but those features reads facts.

The ranker weights and provenance coefficients are unchanged; they apply
to the candidates that remain.

## Consequences

### Positive

- Recall answers from verbatim text (ADR-005's source of truth), not
  from a local model's inference about it.
- Extraction quality stops being on the recall path, so a wrong fact no
  longer displaces a correct passage.
- Smaller packages on average.

### Negative

- Questions that need an aggregate across many episodes ("everything
  about X") lose the one representation that spans episodes, unless a
  consolidation summary covers it. Neither question set tests this well.
- Fact supersession (newer facts replacing older ones) no longer shapes
  recall; an outdated passage can outrank a newer one. Passage recency
  ranking is the open fix (passage-ranking follow-up).
- The extraction pipeline's cost stays while its main consumer goes
  away, which invites the follow-up question of whether to keep it.

### Neutral

- `cli/recall-eval.py` and the comparison harness
  (`.claude/evals/recall-facts-vs-passages-2026-12-19/`, outside the
  repo) re-run the measurement for any namespace.
- Turning `recall_facts` on for a namespace is a config change, not a
  deploy.
