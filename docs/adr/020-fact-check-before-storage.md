# ADR-020: Check extracted facts against the episode before storing them

## Status

Accepted (2026-12-23). Amended 2026-12-24: filler objects and dropped
conditions (see the end).

## Context

The extractor (Qwen3.8, ADR-009) states some facts its episode does not
support. In a blind-labelled sample of 50 of its facts, 39 were correct,
6 vague and 5 wrong. The typical error credits something real to the wrong
subject: a post's author installs GCC, and the fact says the person whose
blog the post links to uses it.

A wrong fact does more damage than a missing one. The episode text stays
searchable (ADR-017), so a missed fact can still be recalled, while a wrong
one is served as knowledge, feeds summaries, and can retire a true fact:
the supersession judge (ADR-019) sees only facts and assumes new ones are
true.

oMLX's build of the same model made fewer errors (1 of 50) but found under
half as many facts. Checking Ollama's facts was tested as a way to keep the
coverage. The prompt was fixed before the first run.

All 283 storable facts from 12 real episodes, one call per episode of up to
94 facts, drops and a random sample of kept facts labelled blind:

| | Thinking off | Thinking on |
|---|---|---|
| Wrong facts caught | 14 of ~18 (76%, range 56-81%) | 14 of ~18 |
| Correct facts lost | 2 of ~238 | 1 of ~238 |
| Added to 92 min of extraction | 5 min | 24 min |

The thinking-off time is flattering: it ran second, with the episode text in
the prompt cache. The shipped schema and batches, run uncached on three of
the episodes, took 217 s against 137 s and gave the same verdict on all 135
facts, so expect about 9% more extraction time.

Totals marked ~ are scaled up from the labelled sample. Eight of the 14
catches are one repeated error in one episode; without that episode it is 6
of about 10. On an older, harder set (mostly gemma4 errors) thinking off
caught 46 of 69 and lost 7 of 116.

## Decision

After fact extraction and before any fact is written, a schema-constrained
LLM call checks the facts against the episode, and the unsupported ones are
not stored.

- **Input.** The episode text and the facts whose subject and object both
  resolved to entities, labelled `F1`…`Fn`. Facts that would be skipped
  anyway are not sent. No facts, no call.
- **Call.** `prompts/fact_check.txt`, on `EXTRACTION_MODEL` with
  `Thinking::Off`. For each fact the model first copies the closest passage,
  then answers `supported` or `unsupported`; the quote makes it look before
  it judges, and is not stored.
- **Batches.** At most 50 facts per call, because the 4,096-token output
  cap holds about 90 typical answers. The episode text comes first in the
  message, so later batches reuse the server's prompt cache.
- **Effect.** An unsupported fact is not inserted, does not corroborate an
  existing fact, and does not reach the supersession judge or procedure
  flagging. Only an explicit `unsupported` drops a fact: a missing verdict,
  an unknown label or contradictory verdicts keep it.
- **Failure.** A failed batch is logged at warn level and its facts are
  kept. Failing the episode would re-run its whole extraction under ADR-007
  backoff.
- **Record.** Each rejected fact is logged, and the list is stored as
  `rejected_facts` in the episode's `extraction_metrics`, so rejections can
  be reviewed without the container's logs. `facts_extracted` in the same
  metrics still counts stored facts only. Forgetting the episode removes
  the list.
- **Runtime page.** The call shows as the `check_facts` stage (ADR-010).

Existing facts are not rechecked. A namespace gets checked facts when it is
re-extracted.

## Consequences

### Positive

- Fewer wrong facts stored, and fewer true facts at risk of being retired
  by one, for about 9% more extraction time.

### Negative

- About a quarter of wrong facts still get through. The usual miss is a
  real quote that does not support the relationship.
- A few correct facts are lost. Their text is still searchable.
- Vague but true facts ("CRG v0.1 contains Section 7") are mostly kept.
- The evidence is small and labelled by one judge (Claude).

### Neutral

- On a retry, a fact stored by an earlier attempt stays even if the new
  attempt's check rejects it, as with any fact a retry fails to restate.
- Changing `EXTRACTION_MODEL` changes the checker too; test both together.

## Reviewing rejections

```sql
SELECT e.id, r->>'subject', r->>'predicate', r->>'object'
FROM loom_episodes e, jsonb_array_elements(e.extraction_metrics->'rejected_facts') r
WHERE e.deleted_at IS NULL
ORDER BY e.processing_last_attempt DESC;
```

## Amendment 2026-12-24: filler objects and dropped conditions

The check passed facts whose object only filled the field (ADR-019
amendment), because the quote matched the predicate. `prompts/fact_check.txt`
gains two reasons for `unsupported`: the text does not say the predicate
about that object, and the fact leaves out a limit the text states.

| Facts dropped | Old check | New check |
|---|---|---|
| Padded, stored facts of 7 episodes | 11 of 25 | 20 of 25 |
| Padded, repeat runs of the old extraction prompt | 0 of 20 | 14 of 20 |
| Good, stored facts of the same 7 episodes | 0 of 71 | 1 of 71 |
| Good, on the 98 bake-off facts labelled correct | 2 of 98 | 3 of 98 |

The condition rule has not been seen to work here: the check dropped neither
of the 2 stored facts missing a condition, nor any of 5 from the new
extraction prompt. The extraction prompt is what reduces those.
